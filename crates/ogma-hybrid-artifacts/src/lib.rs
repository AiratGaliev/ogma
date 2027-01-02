//! OGM-68 deterministic hybrid artifact selection and manifest validation.
//!
//! This is a build-time contract/evidence layer, not a production linker or
//! provider resolver. Native backends remain experimental under OGM-62 NO-GO.

use anyhow::{Context as _, Result, ensure};
use object::{Object, ObjectSymbol};
pub use ogma_bytecode::sha256_hex;
use ogma_bytecode::{parse_json_strict, verify_register_artifact_from_manifest};
use ogma_embedding::{
    CargoProviderTarget, CargoResolvedGraph, CargoResolvedPackage, MAX_NATIVE_PROVIDER_CLOSURE,
    MAX_NATIVE_PROVIDER_DEPTH, NATIVE_PROVIDER_DESCRIPTOR_VERSION, NativeProviderBuildPlan,
    NativeProviderDescriptorV1,
};
use ogma_node_compat::{AdapterAvailability, BuiltinOwner, BuiltinRegistry, ImplementationStatus};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Component, Path, PathBuf},
};

/// Stable identifier for the hybrid artifact manifest format.
pub const HYBRID_ARTIFACT_FORMAT: &str = "ogma.hybrid-artifacts";
/// Version of the serialized hybrid artifact manifest schema.
pub const HYBRID_ARTIFACT_VERSION: &str = "1.2.0";
/// Version of the backend-neutral Core IR contract recorded in the manifest.
pub const CORE_IR_CONTRACT_VERSION: &str = "1.0.0";
/// Version of the portable OGMB container accepted as a fallback artifact.
pub const OGMB_FORMAT_VERSION: &str = "1.0";
/// Version of the native GC root-map protocol required by native entries.
pub const NATIVE_ROOT_PROTOCOL_VERSION: u32 = 1;
/// Reserved module-reference source identifying imports made by the application itself.
pub const APPLICATION_MODULE_SENTINEL: &str = "application";

/// Interpreter-only or evidence-only hybrid build profile.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProfileMode {
    /// Portable interpreter only; no native artifacts or backend dependency.
    InterpreterOnly,
    /// Allows explicitly supplied experimental native candidates.
    HybridCandidate,
}

/// Experimental candidate backend. This does not constitute production selection.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BackendCandidate {
    /// Cranelift 0.137.2 candidate.
    Cranelift,
    /// LLVM 18 / inkwell 0.11 candidate.
    Llvm,
}

impl BackendCandidate {
    fn id(self) -> &'static str {
        match self {
            Self::Cranelift => "cranelift",
            Self::Llvm => "llvm",
        }
    }

    fn toolchain(self) -> &'static str {
        match self {
            Self::Cranelift => "cranelift-codegen 0.137.2",
            Self::Llvm => "LLVM 18; inkwell 0.11.0",
        }
    }
}

/// Per-function diagnostic override. Overrides never change the production backend decision.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SelectionOverride {
    /// Use eligibility and measured profitability.
    Auto,
    /// Keep this function on the portable interpreter.
    ForceInterpreter,
    /// Select an available native candidate for diagnostics, even without profitability evidence.
    ForceNativeCandidate,
}

/// Measured evidence used for break-even selection. Durations are nanoseconds.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProfitabilityEvidence {
    /// Expected calls during the profile lifetime.
    pub expected_invocations: u64,
    /// Interpreter median duration per call.
    pub interpreter_ns_per_call: u64,
    /// Native candidate median duration per call.
    pub native_ns_per_call: u64,
    /// One-time native compilation duration.
    pub native_compile_ns: u64,
}

impl ProfitabilityEvidence {
    /// Rejects missing/zero measurements instead of treating them as free execution.
    pub fn validate(self) -> Result<()> {
        ensure!(
            self.expected_invocations > 0,
            "expected invocation count must be non-zero"
        );
        ensure!(
            self.interpreter_ns_per_call > 0,
            "interpreter timing must be non-zero"
        );
        ensure!(
            self.native_ns_per_call > 0,
            "native timing must be non-zero"
        );
        ensure!(
            self.native_compile_ns > 0,
            "native compilation timing must be non-zero"
        );
        Ok(())
    }

    /// Minimum invocations needed for positive net savings after compilation.
    /// Exact cost parity is not profitable; no positive saving returns None.
    pub fn break_even_invocations(self) -> Option<u64> {
        let saving = self
            .interpreter_ns_per_call
            .checked_sub(self.native_ns_per_call)?;
        if saving == 0 {
            return None;
        }
        let minimum = u128::from(self.native_compile_ns) / u128::from(saving) + 1;
        u64::try_from(minimum).ok()
    }

    fn is_profitable(self) -> bool {
        self.break_even_invocations()
            .is_some_and(|minimum| self.expected_invocations >= minimum)
    }
}

/// Native symbol and entry ABI metadata produced by the native lowering/emission owner.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NativeEntryCandidate {
    /// Identifier of the native object record.
    pub object_id: String,
    /// Linker-visible native entry symbol.
    pub symbol: String,
    /// Calling convention, for example C.
    pub calling_convention: String,
    /// Versioned entry signature understood by the host adapter.
    pub signature: String,
}

/// Portable function artifact supplied by the compiler.
#[derive(Clone, Debug)]
pub struct PortableArtifactInput {
    /// Unique artifact id across all modules.
    pub id: String,
    /// Source module identity; function IDs are only unique within this module.
    pub module_id: String,
    /// Module-local Core IR function id.
    pub function_id: String,
    /// Function name.
    pub function_name: String,
    /// Safe path relative to the manifest directory.
    pub relative_path: String,
    /// Exact verified OGMB bytes.
    pub bytes: Vec<u8>,
}

/// Native object supplied by the native codegen owner.
#[derive(Clone, Debug)]
pub struct NativeObjectInput {
    /// Unique object id.
    pub id: String,
    /// Safe path relative to the manifest directory.
    pub relative_path: String,
    /// Exact target object bytes.
    pub bytes: Vec<u8>,
}

/// Per-function inputs to deterministic path selection.
#[derive(Clone, Debug)]
pub struct FunctionSelectionInput {
    /// Source/module identity for per-module profile overrides.
    pub module_id: String,
    /// Core IR function id.
    pub function_id: String,
    /// Function name.
    pub function_name: String,
    /// Required OGMB fallback artifact id.
    pub portable_artifact_id: String,
    /// None when native lowering is unsupported or no object was emitted.
    pub native_candidate: Option<NativeEntryCandidate>,
    /// Stable lowerer diagnostic codes explaining why native lowering was rejected.
    pub native_ineligibility_reasons: Vec<String>,
    /// None means no defensible profitability evidence exists.
    pub profitability: Option<ProfitabilityEvidence>,
    /// Explicit diagnostic override.
    pub selection_override: SelectionOverride,
    /// Source URI/path for debugging.
    pub source_uri: String,
    /// SHA-256 of the original source bytes.
    pub source_sha256: String,
}

/// Module catalogue entry kind.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HostModuleKind {
    /// Host-provided static module.
    Host,
    /// Builtin from the canonical Node compatibility registry.
    NodeCompatibility,
}

/// Exact selected Node builtin export metadata.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NodeExportRecord {
    /// Selected export name.
    pub name: String,
    /// Stable owning compatibility layer identifier.
    pub owner: String,
    /// Exact registry implementation state.
    pub implementation_status: String,
    /// Exact registry adapter registration state.
    pub availability: String,
    /// Required host permission, if any.
    pub required_capability: Option<String>,
    /// Logical native service requirement, if any.
    pub native_requirement: Option<String>,
}

/// Node compatibility baseline retained in the hybrid manifest.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NodeProfileRecord {
    /// Ogma Node profile version.
    pub profile_version: String,
    /// Node.js reference release.
    pub node_reference_version: String,
    /// Implemented selected exports.
    pub selected_exports: Vec<NodeExportRecord>,
}

/// Resolved module metadata. This is an input from authoritative host/build resolvers,
/// not a second provider registry.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HostModuleDefinition {
    /// Canonical module specifier.
    pub specifier: String,
    /// Descriptor/profile version.
    pub version: String,
    /// Module origin.
    pub kind: HostModuleKind,
    /// Transitive module dependencies.
    pub dependencies: BTreeSet<String>,
    /// Export names available from the selected module descriptor.
    pub exports: BTreeSet<String>,
    /// Required runtime feature flags.
    pub required_features: BTreeSet<String>,
    /// Required host permissions; never conflated with native service IDs.
    pub required_capabilities: BTreeSet<String>,
    /// Required logical native services in the native.* namespace.
    pub native_requirements: BTreeSet<String>,
    /// Present only for Node compatibility modules.
    pub node_profile: Option<NodeProfileRecord>,
}

impl HostModuleDefinition {
    /// Creates a resolved host module record.
    pub fn host(
        specifier: impl Into<String>,
        version: impl Into<String>,
        dependencies: BTreeSet<String>,
        exports: BTreeSet<String>,
        required_features: BTreeSet<String>,
        required_capabilities: BTreeSet<String>,
        native_requirements: BTreeSet<String>,
    ) -> Self {
        Self {
            specifier: specifier.into(),
            version: version.into(),
            kind: HostModuleKind::Host,
            dependencies,
            exports,
            required_features,
            required_capabilities,
            native_requirements,
            node_profile: None,
        }
    }
}

fn is_host_capability_id(value: &str) -> bool {
    !value.is_empty()
        && !value.starts_with("native.")
        && !value.contains('\0')
        && !value.chars().any(char::is_whitespace)
}

fn is_native_service_id(value: &str) -> bool {
    value.strip_prefix("native.").is_some_and(|service| {
        !service.is_empty() && !value.contains('\0') && !value.chars().any(char::is_whitespace)
    })
}

fn builtin_owner_id(owner: BuiltinOwner) -> &'static str {
    match owner {
        BuiltinOwner::Resolver => "resolver",
        BuiltinOwner::NodeBase => "node_base",
        BuiltinOwner::NodeHost => "node_host",
    }
}

fn implementation_status_id(status: ImplementationStatus) -> &'static str {
    match status {
        ImplementationStatus::Supported => "supported",
        ImplementationStatus::Partial => "partial",
        ImplementationStatus::Deferred => "deferred",
        ImplementationStatus::Unsupported => "unsupported",
    }
}

fn adapter_availability_id(availability: AdapterAvailability) -> &'static str {
    match availability {
        AdapterAvailability::Available => "available",
        AdapterAvailability::Deferred => "deferred",
        AdapterAvailability::NotRegistered => "not_registered",
    }
}

/// Builds a Node module record from the canonical builtin registry.
/// Deferred/unregistered exports fail closed and cannot be marked as bundle requirements.
pub fn initial_node_module_definition(
    specifier: &str,
    selected_exports: &[String],
) -> Result<HostModuleDefinition> {
    node_module_definition(&BuiltinRegistry::initial(), specifier, selected_exports)
}

/// Resolves a Node module from the canonical builtin registry.
/// Deferred/unregistered exports fail closed.
pub fn node_module_definition(
    registry: &BuiltinRegistry,
    specifier: &str,
    selected_exports: &[String],
) -> Result<HostModuleDefinition> {
    let module = registry.resolve(specifier).with_context(|| {
        format!("Node builtin {specifier:?} is not in the selected compatibility profile")
    })?;
    ensure!(
        !selected_exports.is_empty(),
        "Node builtin {} must select at least one export",
        module.canonical_specifier
    );

    let mut selected = selected_exports.to_vec();
    selected.sort();
    let mut unique = BTreeSet::new();
    let mut exports = BTreeSet::new();
    let mut required_capabilities = BTreeSet::new();
    let mut native_requirements = BTreeSet::new();
    let mut records = Vec::new();

    for name in selected {
        ensure!(
            unique.insert(name.clone()),
            "Node builtin {} repeats export {name}",
            module.canonical_specifier
        );
        let metadata = module
            .exports
            .iter()
            .find(|item| item.export == name)
            .with_context(|| {
                format!(
                    "Node builtin {} does not export {name}",
                    module.canonical_specifier
                )
            })?;
        ensure!(
            matches!(
                metadata.status,
                ImplementationStatus::Supported | ImplementationStatus::Partial
            ) && metadata.availability == AdapterAvailability::Available,
            "Node builtin {} export {} is not implemented/registered (status={:?}, availability={:?})",
            module.canonical_specifier,
            metadata.export,
            metadata.status,
            metadata.availability
        );
        let capability = metadata
            .required_capability
            .as_ref()
            .map(|item| item.as_str().to_owned());
        let native_requirement = metadata
            .native_requirement
            .as_ref()
            .map(|item| item.as_str().to_owned());
        if let Some(value) = &capability {
            required_capabilities.insert(value.clone());
        }
        if let Some(value) = &native_requirement {
            native_requirements.insert(value.clone());
        }
        exports.insert(metadata.export.clone());
        records.push(NodeExportRecord {
            name: metadata.export.clone(),
            owner: builtin_owner_id(metadata.owner).to_owned(),
            implementation_status: implementation_status_id(metadata.status).to_owned(),
            availability: adapter_availability_id(metadata.availability).to_owned(),
            required_capability: capability,
            native_requirement,
        });
    }

    Ok(HostModuleDefinition {
        specifier: module.canonical_specifier.clone(),
        version: module.profile_version.to_owned(),
        kind: HostModuleKind::NodeCompatibility,
        dependencies: BTreeSet::new(),
        exports,
        required_features: BTreeSet::new(),
        required_capabilities,
        native_requirements,
        node_profile: Some(NodeProfileRecord {
            profile_version: module.profile_version.to_owned(),
            node_reference_version: module.node_reference_version.to_owned(),
            selected_exports: records,
        }),
    })
}

/// A compiler-discovered or native-adapter module reference.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ModuleReference {
    /// Importing module id or the literal application for application roots.
    pub from: String,
    /// Referenced module specifier.
    pub specifier: String,
    /// Required named exports, if known.
    pub imported_names: BTreeSet<String>,
}

/// Resolved module graph input. Resolution and capability granting are owned upstream.
#[derive(Clone, Debug, Default)]
pub struct ModuleGraphInput {
    /// Full known module catalogue from the host/build resolver.
    pub modules: Vec<HostModuleDefinition>,
    /// Explicit application roots.
    pub roots: BTreeSet<String>,
    /// Runtime imports, including statically-known dynamic references.
    pub runtime_imports: Vec<ModuleReference>,
    /// Native adapter/module references to host modules.
    pub native_module_references: Vec<ModuleReference>,
    /// Feature flags enabled by the build profile.
    pub enabled_features: BTreeSet<String>,
    /// Permissions granted by the host.
    pub granted_capabilities: BTreeSet<String>,
    /// Logical Native requirement allow-list from the OGM-25 profile contract.
    /// This is availability only; it never selects or identifies a Rust Provider.
    pub enabled_native_requirements: BTreeSet<String>,
    /// Provider closure resolved by the Host Integration registry against Cargo metadata.
    /// Required Native services cannot be accepted from an unverified string allow-list.
    pub native_provider_plan: Option<NativeProviderBuildPlan>,
}

/// Converts the JSON output of `cargo metadata --format-version 1 --filter-platform TARGET`
/// into the exact package/feature/target inventory consumed by the Native Provider registry.
///
/// This function does not resolve packages or features. Cargo's `resolve.nodes` remains the
/// source of truth, and packages omitted from that target-filtered graph cannot satisfy providers.
pub fn cargo_resolved_graph_from_metadata_json(
    metadata_json: &str,
    target_triple: &str,
    host_root_package_ids: BTreeSet<String>,
) -> Result<CargoResolvedGraph> {
    let metadata: serde_json::Value =
        serde_json::from_str(metadata_json).context("Cargo metadata is not valid JSON")?;
    let packages = metadata
        .get("packages")
        .and_then(serde_json::Value::as_array)
        .context("Cargo metadata has no packages array")?;
    let nodes = metadata
        .get("resolve")
        .and_then(|resolve| resolve.get("nodes"))
        .and_then(serde_json::Value::as_array)
        .context("Cargo metadata has no resolved package nodes; run cargo metadata with a resolved workspace")?;

    let mut resolved_features = BTreeMap::<String, (BTreeSet<String>, BTreeSet<String>)>::new();
    for node in nodes {
        let id = node
            .get("id")
            .and_then(serde_json::Value::as_str)
            .context("Cargo resolve node has no package ID")?;
        let features = node
            .get("features")
            .and_then(serde_json::Value::as_array)
            .context("Cargo resolve node has no feature list")?
            .iter()
            .map(|feature| {
                feature
                    .as_str()
                    .map(str::to_owned)
                    .context("Cargo resolve node contains a non-string feature")
            })
            .collect::<Result<BTreeSet<_>>>()?;
        let dependencies = node
            .get("deps")
            .and_then(serde_json::Value::as_array)
            .context("Cargo resolve node has no dependency list")?
            .iter()
            .map(|dependency| {
                let package_id = dependency
                    .get("pkg")
                    .and_then(serde_json::Value::as_str)
                    .context("Cargo dependency has no package ID")?;
                let dep_kinds = dependency
                    .get("dep_kinds")
                    .and_then(serde_json::Value::as_array)
                    .context("Cargo dependency has no dependency-kind list")?;
                let is_normal = dep_kinds.iter().any(|kind| {
                    kind.get("kind").is_some_and(|value| value.is_null())
                        || kind.get("kind").and_then(serde_json::Value::as_str) == Some("normal")
                });
                Ok((package_id.to_owned(), is_normal))
            })
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .filter_map(|(package_id, is_normal)| is_normal.then_some(package_id))
            .collect::<BTreeSet<_>>();
        ensure!(
            resolved_features
                .insert(id.to_owned(), (features, dependencies))
                .is_none(),
            "Cargo metadata contains duplicate resolved node {id}"
        );
    }

    let mut resolved_packages = Vec::with_capacity(resolved_features.len());
    for (id, (enabled_features, dependencies)) in resolved_features {
        let package = packages
            .iter()
            .find(|package| {
                package.get("id").and_then(serde_json::Value::as_str) == Some(id.as_str())
            })
            .with_context(|| format!("Cargo resolved node {id} has no package record"))?;
        let name = package
            .get("name")
            .and_then(serde_json::Value::as_str)
            .context("Cargo package has no name")?
            .to_owned();
        let version = package
            .get("version")
            .and_then(serde_json::Value::as_str)
            .context("Cargo package has no version")?
            .to_owned();
        let source = package
            .get("source")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
        let targets = package
            .get("targets")
            .and_then(serde_json::Value::as_array)
            .context("Cargo package has no target list")?
            .iter()
            .map(|target| {
                let name = target
                    .get("name")
                    .and_then(serde_json::Value::as_str)
                    .context("Cargo target has no name")?
                    .to_owned();
                let crate_types = target
                    .get("crate_types")
                    .and_then(serde_json::Value::as_array)
                    .context("Cargo target has no crate_types list")?
                    .iter()
                    .map(|kind| {
                        kind.as_str()
                            .map(str::to_owned)
                            .context("Cargo target crate type is not a string")
                    })
                    .collect::<Result<BTreeSet<_>>>()?;
                Ok(CargoProviderTarget { name, crate_types })
            })
            .collect::<Result<Vec<_>>>()?;
        resolved_packages.push(CargoResolvedPackage {
            id,
            name,
            version,
            source,
            enabled_features,
            targets,
            dependencies,
        });
    }
    CargoResolvedGraph::new(target_triple, host_root_package_ids, resolved_packages)
        .map_err(Into::into)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct NativeProviderDescriptorJson {
    descriptor_version: u16,
    provider_id: String,
    version: String,
    abi_major: u16,
    minimum_abi_minor: u16,
    maximum_abi_minor: u16,
    supported_targets: Vec<String>,
    provides: Vec<String>,
    requires: Vec<String>,
    cargo_package_id: String,
    cargo_target_name: String,
    required_cargo_features: Vec<String>,
}

fn unique_native_provider_values(field: &str, values: Vec<String>) -> Result<BTreeSet<String>> {
    let result = values.iter().cloned().collect::<BTreeSet<_>>();
    ensure!(
        result.len() == values.len(),
        "Native Provider field {field} contains duplicate values"
    );
    Ok(result)
}

/// Parses and validates a versioned Native Provider descriptor JSON document.
///
/// Strict JSON parsing rejects duplicate object keys and excessive nesting before
/// deserialization; the typed serde contract rejects unknown fields. Array values are checked
/// for uniqueness before constructing the typed Host Integration descriptor. Runtime
/// registration performs semantic validation again, so JSON parsing is not a trust boundary.
pub fn native_provider_descriptor_from_json(
    descriptor_json: &str,
) -> Result<NativeProviderDescriptorV1> {
    let descriptor_value = parse_json_strict(descriptor_json.as_bytes())
        .context("Native Provider descriptor is not strict JSON")?;
    let parsed: NativeProviderDescriptorJson = serde_json::from_value(descriptor_value)
        .context("Native Provider descriptor violates its v1 JSON shape")?;
    ensure!(
        parsed.descriptor_version == NATIVE_PROVIDER_DESCRIPTOR_VERSION,
        "unsupported Native Provider descriptor version"
    );
    let descriptor = NativeProviderDescriptorV1::new(
        parsed.provider_id,
        parsed.version,
        parsed.abi_major,
        parsed.minimum_abi_minor,
        parsed.maximum_abi_minor,
        unique_native_provider_values("supportedTargets", parsed.supported_targets)?,
        unique_native_provider_values("provides", parsed.provides)?,
        unique_native_provider_values("requires", parsed.requires)?,
        parsed.cargo_package_id,
        parsed.cargo_target_name,
        unique_native_provider_values("requiredCargoFeatures", parsed.required_cargo_features)?,
    );
    descriptor.validate()?;
    Ok(descriptor)
}

/// Runtime ABI version recorded by the application build.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeAbiRecord {
    /// ABI major version.
    pub major: u16,
    /// Minimum compatible ABI minor version.
    pub minimum_minor: u16,
    /// ABI patch version.
    pub patch: u16,
    /// Feature bits advertised by this Runtime.
    pub feature_bits: u64,
}

/// Target identity plus object facts decoded from exact emitted native objects when present.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TargetRecord {
    /// Full target triple.
    pub triple: String,
    /// Object architecture.
    pub architecture: String,
    /// Object format.
    pub object_format: String,
    /// Pointer width.
    pub pointer_width_bits: u8,
    /// Endianness.
    pub endianness: String,
    /// portable for OGMB-only profiles; provider-only when Cargo providers are selected
    /// without emitted native objects; host-proof-only for experimental native objects.
    pub support_status: String,
}

/// Reproducibility and compatibility information.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BuildRecord {
    /// Revision of the compiler/toolchain source used to produce these artifacts.
    pub compiler_revision: String,
    /// Required Ogma Runtime source revision.
    pub required_runtime_revision: String,
    /// Core IR contract version.
    pub core_ir_contract: String,
    /// OGMB bytecode container version.
    pub ogmb_format_version: String,
    /// Explicitly selected experimental candidate.
    pub backend_candidate: Option<String>,
    /// Pinned candidate toolchain, if any.
    pub backend_toolchain: Option<String>,
    /// Must remain false under OGM-62 NO-GO.
    pub production_backend_selected: bool,
    /// Native shadow-root protocol.
    pub native_root_protocol_version: u32,
}

/// Native object inventory derived from the actual object bytes.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NativeObjectRecord {
    /// Unique object id.
    pub id: String,
    /// Safe path relative to the manifest.
    pub relative_path: String,
    /// Exact object size.
    pub size_bytes: u64,
    /// SHA-256 of exact object bytes.
    pub sha256: String,
    /// Decoded object format.
    pub object_format: String,
    /// Decoded architecture.
    pub architecture: String,
    /// Pointer width.
    pub pointer_width_bits: u8,
    /// Endianness.
    pub endianness: String,
    /// All defined symbols.
    pub defined_symbols: BTreeSet<String>,
    /// Linker-visible text/function symbols that may be used as native entries.
    pub exported_function_symbols: BTreeSet<String>,
    /// Undefined symbols to be supplied by the host/linker.
    pub required_symbols: BTreeSet<String>,
}

/// Individually verified portable OGMB artifact.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PortableArtifactRecord {
    /// Unique artifact id across all modules.
    pub id: String,
    /// Source module identity.
    pub module_id: String,
    /// Module-local Core IR function id.
    pub function_id: String,
    /// Function name.
    pub function_name: String,
    /// Safe path relative to the manifest.
    pub relative_path: String,
    /// Exact artifact byte length.
    pub size_bytes: u64,
    /// SHA-256 of exact OGMB bytes.
    pub sha256: String,
    /// Format identifier.
    pub format: String,
    /// Container version.
    pub version: String,
}

/// Exactly one primary execution path for a function.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PrimaryExecutionPath {
    /// Native entry candidate. The portable fallback is always retained.
    NativeAot {
        /// Native object id.
        object_id: String,
        /// Exported symbol.
        symbol: String,
        /// Calling convention.
        calling_convention: String,
        /// Versioned signature.
        signature: String,
    },
    /// Portable interpreter entry.
    PortableInterpreter {
        /// OGMB artifact id.
        artifact_id: String,
    },
}

/// Explicit fallback behavior.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FallbackPolicy {
    /// Native guard/precondition miss falls back to portable OGMB semantics.
    PortableOnGuardFailure,
    /// Interpreter is the only selected path.
    PortableOnly,
}

/// Selected execution path, diagnostic reason and source provenance.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FunctionRecord {
    /// Source/module identity used for module-level profile selection.
    pub module_id: String,
    /// Core IR function id.
    pub function_id: String,
    /// Source function name.
    pub function_name: String,
    /// Exactly one selected primary path.
    pub primary_path: PrimaryExecutionPath,
    /// Required portable fallback artifact id.
    pub portable_fallback_artifact_id: String,
    /// Explicit fallback policy.
    pub fallback_policy: FallbackPolicy,
    /// Stable machine-readable selection reason.
    pub selection_reason: String,
    /// Measured profitability evidence when supplied.
    pub profitability: Option<ProfitabilityEvidence>,
    /// Native lowering rejection diagnostics, empty when a candidate was accepted.
    pub native_ineligibility_reasons: Vec<String>,
    /// Original source URI.
    pub source_uri: String,
    /// SHA-256 of original source bytes.
    pub source_sha256: String,
}

/// Per-module policy and derived execution-path inventory.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ModuleExecutionRecord {
    /// Stable source/module identity.
    pub module_id: String,
    /// Effective module profile after application defaults and overrides.
    pub profile_mode: ProfileMode,
    /// All function IDs in deterministic order.
    pub function_ids: Vec<String>,
    /// Functions assigned to native AOT.
    pub native_function_ids: Vec<String>,
    /// Functions assigned to portable OGMB.
    pub portable_function_ids: Vec<String>,
}

/// Native host-module entry point emitted by a native backend/runtime adapter.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NativeModuleEntryRecord {
    /// Host module which owns this entry point.
    pub module_id: String,
    /// Native object containing the entry.
    pub object_id: String,
    /// Host-module export mapped to this native symbol.
    pub export_name: String,
    /// Linker-visible symbol.
    pub symbol: String,
    /// Calling convention.
    pub calling_convention: String,
    /// Versioned signature understood by the Runtime adapter.
    pub signature: String,
}

/// One provider's Cargo provenance and linkable target retained in a manifest.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NativeProviderRecord {
    /// Stable provider identity.
    pub provider_id: String,
    /// Provider semantic version.
    pub version: String,
    /// OGM ABI major supported by this provider.
    pub abi_major: u16,
    /// Minimum OGM ABI minor supported by this provider.
    pub minimum_abi_minor: u16,
    /// Maximum OGM ABI minor supported by this provider.
    pub maximum_abi_minor: u16,
    /// Target triples declared by the Provider descriptor.
    pub supported_targets: BTreeSet<String>,
    /// Logical Native requirements implemented by this Provider.
    pub provides: BTreeSet<String>,
    /// Logical Native requirements consumed by this Provider.
    pub requires: BTreeSet<String>,
    /// Cargo features declared as required by the Provider descriptor.
    pub required_cargo_features: BTreeSet<String>,
    /// Exact Cargo package ID.
    pub cargo_package_id: String,
    /// Cargo package name.
    pub cargo_package_name: String,
    /// Cargo-resolved package version.
    pub cargo_package_version: String,
    /// Cargo source identity; absent for local workspace packages.
    pub cargo_source: Option<String>,
    /// Features Cargo enabled for this package and target.
    pub cargo_enabled_features: BTreeSet<String>,
    /// Cargo library target selected for this provider.
    pub cargo_target_name: String,
    /// Crate types emitted by the selected Cargo target.
    pub artifact_crate_types: BTreeSet<String>,
}

/// One logical requirement-to-provider mapping in the resolved closure.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NativeRequirementProviderRecord {
    /// Logical Native requirement ID.
    pub requirement_id: String,
    /// Selected provider ID.
    pub provider_id: String,
}

/// One included native library target in the provider build plan.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NativeProviderArtifactRecord {
    /// Provider that owns this artifact.
    pub provider_id: String,
    /// Exact Cargo package ID.
    pub cargo_package_id: String,
    /// Cargo library target name.
    pub cargo_target_name: String,
    /// Static library crate types selected for linking.
    pub crate_types: BTreeSet<String>,
    /// Cargo features required by the provider descriptor and verified as enabled.
    pub required_features: BTreeSet<String>,
}

/// Deterministic Native Provider closure composed with the retained Host Module graph.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NativeProviderPlanRecord {
    /// Version of the Native Provider descriptor/plan contract.
    pub version: u16,
    /// Rust target triple validated against Cargo metadata.
    pub target_triple: String,
    /// Runtime ABI major used for provider compatibility checks.
    pub runtime_abi_major: u16,
    /// Runtime ABI minor used for provider compatibility checks.
    pub runtime_abi_minor: u16,
    /// Native requirements declared by the retained Host Module closure.
    pub root_requirements: BTreeSet<String>,
    /// Complete root and transitive requirement mappings.
    pub requirement_mappings: Vec<NativeRequirementProviderRecord>,
    /// Unique selected providers in stable provider-ID order.
    pub providers: Vec<NativeProviderRecord>,
    /// Native Cargo library targets included by the plan.
    pub native_artifacts: Vec<NativeProviderArtifactRecord>,
}

/// Complete validated module closure and feature-strip result.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ModuleGraphRecord {
    /// Explicit application roots plus application-level import/native-reference targets.
    pub roots: BTreeSet<String>,
    /// Retained module dependency closure in canonical order.
    pub included_modules: Vec<HostModuleDefinition>,
    /// Known modules removed by feature/profile stripping.
    pub stripped_modules: Vec<String>,
    /// All runtime imports.
    pub runtime_imports: Vec<ModuleReference>,
    /// All native references.
    pub native_module_references: Vec<ModuleReference>,
    /// Required feature flags of the included closure.
    pub required_features: BTreeSet<String>,
    /// Required host capabilities of the included closure.
    pub required_capabilities: BTreeSet<String>,
    /// Required logical native services of the included closure.
    pub required_native_services: BTreeSet<String>,
    /// Logical Native requirement allow-list supplied by the selected Host Module profile.
    pub enabled_native_requirements: BTreeSet<String>,
    /// Validated provider closure for those services, absent when none are required.
    pub native_provider_plan: Option<NativeProviderPlanRecord>,
}

/// Resolved logical runtime-component profile snapshot produced by the OGM-28 validator.
///
/// Ogma consumes this projection; it does not reimplement the component dependency resolver.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeComponentProfileRecord {
    /// Stable profile ID from contracts/runtime-profiles/v1/profiles.json.
    pub profile_id: String,
    /// Logical build mode.
    pub build_mode: String,
    /// Logical execution backend.
    pub execution_backend: String,
    /// Logical host-compatibility overlay.
    pub host_compatibility: String,
    /// Exact transitive component closure from the validator report.
    pub included_components: BTreeSet<String>,
    /// Components excluded by the validated profile.
    pub stripped_components: BTreeSet<String>,
    /// Logical feature flags derived by the validator from the included component closure.
    pub feature_flags: BTreeSet<String>,
    /// SHA-256 of the exact OGM-28 report used to construct this snapshot.
    pub report_sha256: String,
    /// Repository revision recorded by the profile validator, when available.
    pub repository_revision: Option<String>,
}

/// Parses one already-validated profile plan from the OGM-28 validator report.
pub fn runtime_component_profile_from_report_json(
    report_json: &str,
    profile_id: &str,
) -> Result<RuntimeComponentProfileRecord> {
    let report: serde_json::Value = parse_json_strict(report_json.as_bytes())
        .context("runtime profile report is not strict JSON")?;
    ensure!(
        report.get("result").and_then(serde_json::Value::as_str) == Some("PASS")
            && report
                .get("contractVersion")
                .and_then(serde_json::Value::as_u64)
                == Some(1),
        "runtime profile report is not a passing v1 OGM-28 report"
    );
    let plan = report
        .get("profilePlans")
        .and_then(|plans| plans.get(profile_id))
        .with_context(|| format!("runtime profile report has no profile {profile_id:?}"))?;
    let string = |key: &str| -> Result<String> {
        plan.get(key)
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
            .with_context(|| format!("runtime profile {profile_id} has no string field {key}"))
    };
    let string_set = |key: &str| -> Result<BTreeSet<String>> {
        let values = plan
            .get(key)
            .and_then(serde_json::Value::as_array)
            .with_context(|| format!("runtime profile {profile_id} has no array field {key}"))?;
        let parsed = values
            .iter()
            .map(|value| {
                value.as_str().map(str::to_owned).with_context(|| {
                    format!("runtime profile {profile_id} field {key} contains a non-string")
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let set = parsed.iter().cloned().collect::<BTreeSet<_>>();
        ensure!(
            set.len() == parsed.len(),
            "runtime profile {profile_id} field {key} contains duplicates"
        );
        Ok(set)
    };
    Ok(RuntimeComponentProfileRecord {
        profile_id: profile_id.to_owned(),
        build_mode: string("buildMode")?,
        execution_backend: string("executionBackend")?,
        host_compatibility: string("hostCompatibility")?,
        included_components: string_set("includedComponents")?,
        stripped_components: string_set("strippedComponents")?,
        feature_flags: string_set("featureFlags")?,
        report_sha256: sha256_hex(report_json.as_bytes()),
        repository_revision: report
            .get("repositoryRevision")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned),
    })
}

/// Versioned hybrid manifest consumed/validated before linking or execution.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HybridManifest {
    /// Format id.
    pub format: String,
    /// Manifest schema version.
    pub version: String,
    /// Explicit profile.
    pub profile_mode: ProfileMode,
    /// Experimental candidate backend.
    pub backend_candidate: Option<BackendCandidate>,
    /// Target facts/status.
    pub target: TargetRecord,
    /// Runtime ABI compatibility.
    pub runtime_abi: RuntimeAbiRecord,
    /// Enabled feature flags.
    pub feature_flags: BTreeSet<String>,
    /// Build and compatibility contract.
    pub build: BuildRecord,
    /// Full host/Node dependency closure.
    pub module_graph: ModuleGraphRecord,
    /// Resolved logical runtime-component profile used to validate Host Integration inclusion.
    pub runtime_component_profile: Option<RuntimeComponentProfileRecord>,
    /// Native object inventory.
    pub native_objects: Vec<NativeObjectRecord>,
    /// Native entry points owned by retained host modules.
    pub native_module_entries: Vec<NativeModuleEntryRecord>,
    /// Portable function artifacts.
    pub portable_artifacts: Vec<PortableArtifactRecord>,
    /// Per-module selection policy and execution-path inventory.
    pub modules: Vec<ModuleExecutionRecord>,
    /// Per-function primary path/fallback map.
    pub functions: Vec<FunctionRecord>,
}

impl HybridManifest {
    /// Validates schema, execution-path uniqueness and cross-references.
    pub fn validate_contract(&self) -> Result<()> {
        ensure!(
            self.format == HYBRID_ARTIFACT_FORMAT,
            "unsupported hybrid manifest format"
        );
        ensure!(
            self.version == HYBRID_ARTIFACT_VERSION,
            "unsupported hybrid manifest version"
        );
        ensure!(
            self.build.core_ir_contract == CORE_IR_CONTRACT_VERSION
                && self.build.ogmb_format_version == OGMB_FORMAT_VERSION,
            "unsupported Core IR or OGMB contract version"
        );
        ensure!(
            is_git_revision(&self.build.compiler_revision)
                && is_git_revision(&self.build.required_runtime_revision),
            "compiler and required Runtime revisions must be full Git commit SHAs"
        );
        ensure!(
            self.build.backend_toolchain.as_deref()
                == self.backend_candidate.map(BackendCandidate::toolchain),
            "manifest backend toolchain does not match the selected candidate"
        );
        ensure!(
            self.feature_flags
                .iter()
                .all(|item| !item.trim().is_empty()),
            "manifest feature flags cannot contain empty identifiers"
        );
        ensure!(
            self.module_graph
                .required_features
                .is_subset(&self.feature_flags),
            "manifest feature flags omit a required host/module feature"
        );
        validate_native_provider_plan(&self.module_graph, self.runtime_abi)?;
        if let Some(provider_plan) = &self.module_graph.native_provider_plan {
            ensure!(
                provider_plan.target_triple == self.target.triple,
                "Native Provider Cargo target differs from the application target"
            );
        }
        validate_runtime_component_profile(
            self.runtime_component_profile.as_ref(),
            &self.feature_flags,
            self.module_graph.native_provider_plan.is_some(),
            &self.module_graph,
        )?;
        ensure!(
            self.functions
                .windows(2)
                .all(|pair| (&pair[0].module_id, &pair[0].function_id)
                    < (&pair[1].module_id, &pair[1].function_id)),
            "function records are not in canonical module/function-id order"
        );
        ensure!(
            self.modules
                .windows(2)
                .all(|pair| pair[0].module_id < pair[1].module_id),
            "module execution records are not in canonical module-id order"
        );
        ensure!(
            self.native_objects
                .windows(2)
                .all(|pair| pair[0].id < pair[1].id),
            "native object records are not in canonical id order"
        );
        ensure!(
            self.portable_artifacts
                .windows(2)
                .all(|pair| pair[0].id < pair[1].id),
            "portable artifact records are not in canonical id order"
        );
        ensure!(
            self.native_module_entries.windows(2).all(|pair| (
                &pair[0].module_id,
                &pair[0].export_name
            ) < (
                &pair[1].module_id,
                &pair[1].export_name
            )),
            "native module entries are not in canonical order"
        );
        ensure!(
            !self.build.production_backend_selected,
            "OGM-68 must not select a production backend"
        );
        if self.native_objects.is_empty() {
            if let Some(provider_plan) = &self.module_graph.native_provider_plan {
                ensure!(
                    self.target.triple == provider_plan.target_triple
                        && self.target.architecture == "not_emitted"
                        && self.target.object_format == "not_emitted"
                        && self.target.pointer_width_bits == 0
                        && self.target.endianness == "not_applicable"
                        && self.target.support_status == "provider-only",
                    "provider-only target metadata is inconsistent"
                );
            } else {
                ensure!(
                    self.target.triple == "portable"
                        && self.target.architecture == "portable"
                        && self.target.object_format == "none"
                        && self.target.pointer_width_bits == 0
                        && self.target.endianness == "not_applicable"
                        && self.target.support_status == "portable",
                    "portable-only target metadata is inconsistent"
                );
            }
        } else {
            ensure!(
                self.target.triple == "x86_64-unknown-linux-gnu"
                    && self.target.architecture == "X86_64"
                    && self.target.object_format == "Elf"
                    && self.target.pointer_width_bits == 64
                    && self.target.endianness == "little"
                    && self.target.support_status == "host-proof-only",
                "native target must remain host-proof-only on x86_64-unknown-linux-gnu under OGM-62 NO-GO"
            );
            let required_native_features = ogma_embedding::FEATURE_NATIVE_ROOT_FRAMES
                | ogma_embedding::FEATURE_NATIVE_EXECUTION_POLLS;
            ensure!(
                self.runtime_abi.feature_bits & required_native_features
                    == required_native_features,
                "native artifact manifest omits required Runtime ABI features"
            );
        }
        ensure!(
            self.runtime_abi.major > 0,
            "runtime ABI major version is required"
        );
        ensure!(
            self.build.native_root_protocol_version == NATIVE_ROOT_PROTOCOL_VERSION,
            "native root protocol mismatch"
        );
        ensure!(
            self.build.backend_candidate.as_deref()
                == self.backend_candidate.map(BackendCandidate::id),
            "manifest and build record backend candidates disagree"
        );
        if self.profile_mode == ProfileMode::InterpreterOnly {
            ensure!(
                self.backend_candidate.is_none()
                    && self.native_objects.is_empty()
                    && self.native_module_entries.is_empty()
                    && self.functions.iter().all(|item| matches!(
                        &item.primary_path,
                        PrimaryExecutionPath::PortableInterpreter { .. }
                    )),
                "interpreter-only manifest must not retain native AOT dependencies"
            );
        } else {
            ensure!(
                self.backend_candidate.is_some() || self.native_objects.is_empty(),
                "native objects need an explicit candidate backend"
            );
        }

        if !self.native_objects.is_empty() {
            ensure!(
                self.target.triple == "x86_64-unknown-linux-gnu"
                    && self.target.architecture == "X86_64"
                    && self.target.object_format == "Elf"
                    && self.target.pointer_width_bits == 64
                    && self.target.endianness == "little",
                "native object inventory does not match the initially supported x86_64 ELF target"
            );
        }
        let objects = self
            .native_objects
            .iter()
            .map(|item| (item.id.as_str(), item))
            .collect::<BTreeMap<_, _>>();
        let artifacts = self
            .portable_artifacts
            .iter()
            .map(|item| (item.id.as_str(), item))
            .collect::<BTreeMap<_, _>>();
        ensure!(
            objects.len() == self.native_objects.len(),
            "duplicate native object id"
        );
        ensure!(
            artifacts.len() == self.portable_artifacts.len(),
            "duplicate portable artifact id"
        );
        let mut artifact_paths = BTreeSet::new();
        for item in self
            .native_objects
            .iter()
            .map(|item| &item.relative_path)
            .chain(
                self.portable_artifacts
                    .iter()
                    .map(|item| &item.relative_path),
            )
        {
            ensure!(
                artifact_paths.insert(item.as_str()),
                "duplicate artifact path {item}"
            );
        }
        ensure!(
            self.native_objects.iter().all(|item| !item.id.trim().is_empty())
                && self.portable_artifacts.iter().all(|item| !item.id.trim().is_empty() && !item.function_name.trim().is_empty()),
            "artifact IDs and portable function names are required"
        );

        let module_records = self
            .modules
            .iter()
            .map(|item| (item.module_id.as_str(), item))
            .collect::<BTreeMap<_, _>>();
        ensure!(
            module_records.len() == self.modules.len(),
            "duplicate module execution record"
        );
        let mut module_functions = BTreeMap::<&str, Vec<&FunctionRecord>>::new();
        for function in &self.functions {
            ensure!(
                !function.module_id.trim().is_empty(),
                "function module id is required"
            );
            ensure!(
                module_records.contains_key(function.module_id.as_str()),
                "function {} references missing module {}",
                function.function_id,
                function.module_id
            );
            module_functions
                .entry(function.module_id.as_str())
                .or_default()
                .push(function);
        }
        ensure!(
            module_functions.len() == module_records.len(),
            "manifest has empty or unreferenced module execution records"
        );
        for module in &self.modules {
            ensure!(
                !module.module_id.trim().is_empty(),
                "module execution id is required"
            );
            ensure!(
                self.profile_mode != ProfileMode::InterpreterOnly
                    || module.profile_mode == ProfileMode::InterpreterOnly,
                "interpreter-only application contains hybrid module {}",
                module.module_id
            );
            let records = module_functions
                .get(module.module_id.as_str())
                .context("module execution record has no functions")?;
            let mut all = records
                .iter()
                .map(|item| item.function_id.clone())
                .collect::<Vec<_>>();
            let mut native = records
                .iter()
                .filter(|item| matches!(&item.primary_path, PrimaryExecutionPath::NativeAot { .. }))
                .map(|item| item.function_id.clone())
                .collect::<Vec<_>>();
            let mut portable_only = records
                .iter()
                .filter(|item| {
                    matches!(
                        &item.primary_path,
                        PrimaryExecutionPath::PortableInterpreter { .. }
                    )
                })
                .map(|item| item.function_id.clone())
                .collect::<Vec<_>>();
            all.sort();
            native.sort();
            portable_only.sort();
            ensure!(
                all == module.function_ids,
                "module {} function inventory is inconsistent",
                module.module_id
            );
            ensure!(
                native == module.native_function_ids,
                "module {} native function inventory is inconsistent",
                module.module_id
            );
            ensure!(
                portable_only == module.portable_function_ids,
                "module {} portable function inventory is inconsistent",
                module.module_id
            );
            ensure!(
                module.profile_mode != ProfileMode::InterpreterOnly || native.is_empty(),
                "interpreter-only module {} contains native functions",
                module.module_id
            );
        }

        let mut ids = BTreeSet::new();
        let mut used_portable_artifacts = BTreeSet::new();
        for function in &self.functions {
            if let Some(evidence) = function.profitability {
                evidence.validate()?;
            }
            ensure!(
                !function.source_uri.trim().is_empty(),
                "function source URI is required"
            );
            ensure!(
                !function.function_name.trim().is_empty(),
                "function name is required"
            );
            ensure!(
                !function
                    .native_ineligibility_reasons
                    .iter()
                    .any(|reason| reason.trim().is_empty())
                    && !function
                        .native_ineligibility_reasons
                        .windows(2)
                        .any(|pair| pair[0] >= pair[1]),
                "native ineligibility reasons must be non-empty, unique and sorted"
            );
            ensure!(
                !function.function_id.trim().is_empty()
                    && ids.insert((function.module_id.as_str(), function.function_id.as_str())),
                "empty or duplicate module-local function id {}::{}",
                function.module_id,
                function.function_id
            );
            ensure!(
                used_portable_artifacts.insert(function.portable_fallback_artifact_id.as_str()),
                "portable artifact {} is assigned to multiple functions",
                function.portable_fallback_artifact_id
            );
            let fallback = artifacts
                .get(function.portable_fallback_artifact_id.as_str())
                .with_context(|| {
                    format!(
                        "function {} lacks portable fallback {}",
                        function.function_id, function.portable_fallback_artifact_id
                    )
                })?;
            ensure!(
                fallback.module_id == function.module_id
                    && fallback.function_id == function.function_id
                    && fallback.function_name == function.function_name,
                "portable fallback belongs to another module/function/name"
            );
            ensure!(
                is_sha256(&function.source_sha256),
                "invalid source SHA-256 for {}",
                function.function_id
            );
            ensure!(
                !function.selection_reason.trim().is_empty(),
                "function selection reason is required"
            );
            match &function.primary_path {
                PrimaryExecutionPath::NativeAot {
                    object_id,
                    symbol,
                    calling_convention,
                    signature,
                } => {
                    ensure!(
                        self.profile_mode == ProfileMode::HybridCandidate,
                        "interpreter-only manifest contains a native function"
                    );
                    let object = objects
                        .get(object_id.as_str())
                        .with_context(|| format!("missing native object {object_id}"))?;
                    ensure!(
                        object.exported_function_symbols.contains(symbol),
                        "native entry {symbol} is not an exported function in object {object_id}"
                    );
                    ensure!(
                        !calling_convention.trim().is_empty() && is_versioned_signature(signature),
                        "native ABI metadata requires a calling convention and versioned signature"
                    );
                    ensure!(
                        function.fallback_policy == FallbackPolicy::PortableOnGuardFailure,
                        "native selection must retain a portable guard-failure path"
                    );
                    ensure!(
                        function.native_ineligibility_reasons.is_empty(),
                        "native path contradicts lowerer ineligibility diagnostics"
                    );
                    match function.selection_reason.as_str() {
                        "override.force_native_candidate_diagnostic_only" => {}
                        "profitability.break_even_reached" => ensure!(
                            function
                                .profitability
                                .is_some_and(ProfitabilityEvidence::is_profitable),
                            "native profitability selection lacks break-even evidence"
                        ),
                        reason => anyhow::bail!("invalid native selection reason {reason:?}"),
                    }
                }
                PrimaryExecutionPath::PortableInterpreter { artifact_id } => {
                    ensure!(
                        function.fallback_policy == FallbackPolicy::PortableOnly,
                        "interpreter path must use PortableOnly"
                    );
                    ensure!(
                        artifact_id == &function.portable_fallback_artifact_id,
                        "interpreter primary and fallback artifacts disagree"
                    );
                    match function.selection_reason.as_str() {
                        "profile.interpreter_only" => ensure!(
                            module_records[function.module_id.as_str()].profile_mode
                                == ProfileMode::InterpreterOnly,
                            "interpreter-only selection reason has a hybrid module profile"
                        ),
                        "override.force_interpreter" => {}
                        "profitability.profile_missing" => ensure!(
                            function.profitability.is_none(),
                            "missing-profitability reason has profitability evidence"
                        ),
                        "profitability.below_break_even_or_no_saving" => ensure!(
                            function
                                .profitability
                                .is_some_and(|evidence| !evidence.is_profitable()),
                            "below-break-even reason does not match profitability evidence"
                        ),
                        "native.ineligible_or_unsupported" => ensure!(
                            function.native_ineligibility_reasons.is_empty(),
                            "generic ineligibility reason omits lowerer diagnostics"
                        ),
                        reason if reason.starts_with("native.ineligible.") => {
                            let diagnostic = reason.trim_start_matches("native.ineligible.");
                            ensure!(
                                !function.native_ineligibility_reasons.is_empty()
                                    && diagnostic
                                        == function.native_ineligibility_reasons.join(","),
                                "native ineligibility selection reason does not match its diagnostics"
                            );
                        }
                        reason => anyhow::bail!("invalid portable selection reason {reason:?}"),
                    }
                }
            }
        }
        ensure!(
            used_portable_artifacts.len() == artifacts.len(),
            "manifest contains unreferenced portable artifacts"
        );
        let mut referenced_native_objects = self
            .functions
            .iter()
            .filter_map(|function| {
                if let PrimaryExecutionPath::NativeAot { object_id, .. } = &function.primary_path {
                    Some(object_id.as_str())
                } else {
                    None
                }
            })
            .collect::<BTreeSet<_>>();
        let mut native_entries = BTreeSet::new();
        for entry in &self.native_module_entries {
            referenced_native_objects.insert(entry.object_id.as_str());
            ensure!(
                native_entries.insert((entry.module_id.as_str(), entry.symbol.as_str())),
                "duplicate native module entry {}::{}",
                entry.module_id,
                entry.symbol
            );
            let module = self
                .module_graph
                .included_modules
                .iter()
                .find(|item| item.specifier == entry.module_id)
                .with_context(|| {
                    format!(
                        "native entry references missing host module {}",
                        entry.module_id
                    )
                })?;
            ensure!(
                module.exports.contains(&entry.export_name),
                "native entry export {} is absent from module {}",
                entry.export_name,
                entry.module_id
            );
            ensure!(
                self.module_graph
                    .native_module_references
                    .iter()
                    .any(|reference| reference.specifier == entry.module_id
                        && reference.imported_names.contains(&entry.export_name)),
                "native module entry {}::{} is not part of the native import graph",
                entry.module_id,
                entry.export_name
            );
            let object = objects.get(entry.object_id.as_str()).with_context(|| {
                format!(
                    "native module entry references missing object {}",
                    entry.object_id
                )
            })?;
            ensure!(
                object.exported_function_symbols.contains(&entry.symbol),
                "native module entry symbol {} is not an exported function in object {}",
                entry.symbol,
                entry.object_id
            );
            ensure!(
                !entry.calling_convention.trim().is_empty()
                    && is_versioned_signature(&entry.signature),
                "native module entry ABI metadata requires a calling convention and versioned signature"
            );
        }
        ensure!(
            referenced_native_objects.len() == objects.len(),
            "manifest contains unreferenced native objects"
        );
        for object in &self.native_objects {
            ensure!(
                is_safe_relative_path(&object.relative_path),
                "unsafe native object path {}",
                object.relative_path
            );
            ensure!(
                is_sha256(&object.sha256),
                "invalid native object digest {}",
                object.id
            );
        }
        for artifact in &self.portable_artifacts {
            ensure!(
                is_safe_relative_path(&artifact.relative_path),
                "unsafe portable path {}",
                artifact.relative_path
            );
            ensure!(
                is_sha256(&artifact.sha256),
                "invalid portable digest {}",
                artifact.id
            );
            ensure!(
                artifact.format == "ogma.ogmb" && artifact.version == OGMB_FORMAT_VERSION,
                "unsupported OGMB format/version"
            );
        }
        validate_module_graph_record(&self.module_graph)?;
        Ok(())
    }

    /// Canonical deterministic JSON with contract validation.
    pub fn to_deterministic_json(&self) -> Result<Vec<u8>> {
        self.validate_contract()?;
        serde_json::to_vec(self).context("serialize hybrid manifest")
    }

    /// Verifies every referenced artifact, hash, size and OGMB verifier result.
    pub fn validate_artifacts(&self, artifact_root: &Path) -> Result<()> {
        self.validate_contract()?;
        let root = artifact_root
            .canonicalize()
            .with_context(|| format!("canonicalize artifact root {}", artifact_root.display()))?;
        for artifact in &self.portable_artifacts {
            let path = resolve_artifact_path(&root, &artifact.relative_path)?;
            let bytes = fs::read(&path)
                .with_context(|| format!("read portable artifact {}", path.display()))?;
            ensure!(
                bytes.len() as u64 == artifact.size_bytes,
                "OGMB size mismatch for {}",
                artifact.id
            );
            ensure!(
                sha256_hex(&bytes) == artifact.sha256,
                "OGMB SHA-256 mismatch for {}",
                artifact.id
            );
            verify_portable_artifact_identity(
                &bytes,
                &artifact.function_id,
                &artifact.function_name,
            )
            .with_context(|| {
                format!(
                    "OGMB artifact {} does not contain its manifest-selected function",
                    artifact.id
                )
            })?;
        }
        for item in &self.native_objects {
            let path = resolve_artifact_path(&root, &item.relative_path)?;
            let bytes = fs::read(&path)
                .with_context(|| format!("read native object {}", path.display()))?;
            ensure!(
                bytes.len() as u64 == item.size_bytes,
                "native object size mismatch for {}",
                item.id
            );
            ensure!(
                sha256_hex(&bytes) == item.sha256,
                "native object SHA-256 mismatch for {}",
                item.id
            );
            let decoded = decode_native_object(&bytes)?;
            ensure!(
                decoded.object_format == item.object_format
                    && decoded.architecture == item.architecture
                    && decoded.pointer_width_bits == item.pointer_width_bits
                    && decoded.endianness == item.endianness
                    && decoded.defined_symbols == item.defined_symbols
                    && decoded.exported_function_symbols == item.exported_function_symbols
                    && decoded.required_symbols == item.required_symbols,
                "native object inventory changed for {}",
                item.id
            );
        }
        Ok(())
    }
}

/// Inputs to the hybrid manifest producer.
#[derive(Clone, Debug)]
pub struct HybridBuildInput {
    /// Application-wide default profile.
    pub profile_mode: ProfileMode,
    /// Optional per-module profile overrides; modules default to profile_mode.
    pub module_profile_modes: BTreeMap<String, ProfileMode>,
    /// Must be None for interpreter-only.
    pub backend_candidate: Option<BackendCandidate>,
    /// Exact source revision of the compiler that emitted these artifacts.
    pub compiler_revision: String,
    /// Exact source revision of the required Ogma Runtime.
    pub required_runtime_revision: String,
    /// Target triple for object generation.
    pub target_triple: String,
    /// Runtime ABI version and feature bits.
    pub runtime_abi: RuntimeAbiRecord,
    /// Enabled profile features.
    pub feature_flags: BTreeSet<String>,
    /// Resolved logical runtime-component profile snapshot from the OGM-28 validator.
    pub runtime_component_profile: Option<RuntimeComponentProfileRecord>,
    /// Already-resolved host/Node graph and grants.
    pub module_graph: ModuleGraphInput,
    /// Native object inputs.
    pub native_objects: Vec<NativeObjectInput>,
    /// Native entries exported by retained host/runtime modules.
    pub native_module_entries: Vec<NativeModuleEntryRecord>,
    /// Portable OGMB inputs.
    pub portable_artifacts: Vec<PortableArtifactInput>,
    /// Function-level selector inputs.
    pub functions: Vec<FunctionSelectionInput>,
}

/// Builds a deterministic manifest and verifies OGMB/object inputs before accepting them.
pub fn build_manifest(input: HybridBuildInput) -> Result<HybridManifest> {
    ensure!(
        is_git_revision(&input.compiler_revision),
        "compiler revision must be a full Git commit SHA"
    );
    ensure!(
        is_git_revision(&input.required_runtime_revision),
        "required Runtime revision must be a full Git commit SHA"
    );
    ensure!(
        !input.target_triple.trim().is_empty(),
        "target triple is required"
    );
    if input.profile_mode == ProfileMode::InterpreterOnly {
        ensure!(
            input.backend_candidate.is_none()
                && input.native_objects.is_empty()
                && input.native_module_entries.is_empty(),
            "interpreter-only profile cannot include AOT objects/backends"
        );
        ensure!(
            input
                .functions
                .iter()
                .all(|item| item.selection_override != SelectionOverride::ForceNativeCandidate),
            "interpreter-only profile cannot force a native candidate"
        );
    }
    if !input.native_objects.is_empty() {
        ensure!(
            input.backend_candidate.is_some(),
            "native objects require an explicit backend candidate"
        );
        ensure!(
            input.target_triple == "x86_64-unknown-linux-gnu",
            "native AOT evidence is currently limited to x86_64-unknown-linux-gnu; got {}",
            input.target_triple
        );
    }

    let mut module_profiles = BTreeMap::<String, ProfileMode>::new();
    for function in &input.functions {
        ensure!(
            !function.module_id.trim().is_empty(),
            "function module id is required"
        );
        let mode = input
            .module_profile_modes
            .get(&function.module_id)
            .copied()
            .unwrap_or(input.profile_mode);
        ensure!(
            input.profile_mode != ProfileMode::InterpreterOnly
                || mode == ProfileMode::InterpreterOnly,
            "an interpreter-only application cannot promote module {} to hybrid",
            function.module_id
        );
        if let Some(previous) = module_profiles.insert(function.module_id.clone(), mode) {
            ensure!(
                previous == mode,
                "module {} has conflicting profile policies",
                function.module_id
            );
        }
    }
    for module_id in input.module_profile_modes.keys() {
        ensure!(
            module_profiles.contains_key(module_id),
            "module profile override references unknown module {module_id}"
        );
    }

    let first = input
        .native_objects
        .first()
        .map(|item| decode_native_object(&item.bytes))
        .transpose()?;
    if let Some(object) = &first {
        ensure!(
            object.architecture == "X86_64"
                && object.object_format == "Elf"
                && object.pointer_width_bits == 64
                && object.endianness == "little",
            "native object does not match the initially supported x86_64 ELF target"
        );
    }
    let target = first
        .as_ref()
        .map(|item| TargetRecord {
            triple: input.target_triple.clone(),
            architecture: item.architecture.clone(),
            object_format: item.object_format.clone(),
            pointer_width_bits: item.pointer_width_bits,
            endianness: item.endianness.clone(),
            support_status: "host-proof-only".to_owned(),
        })
        .unwrap_or_else(|| {
            if input.module_graph.native_provider_plan.is_some() {
                TargetRecord {
                    triple: input.target_triple.clone(),
                    architecture: "not_emitted".to_owned(),
                    object_format: "not_emitted".to_owned(),
                    pointer_width_bits: 0,
                    endianness: "not_applicable".to_owned(),
                    support_status: "provider-only".to_owned(),
                }
            } else {
                TargetRecord {
                    triple: "portable".to_owned(),
                    architecture: "portable".to_owned(),
                    object_format: "none".to_owned(),
                    pointer_width_bits: 0,
                    endianness: "not_applicable".to_owned(),
                    support_status: "portable".to_owned(),
                }
            }
        });

    let mut native_objects = Vec::new();
    let mut object_ids = BTreeSet::new();
    for item in input.native_objects {
        ensure!(
            object_ids.insert(item.id.clone()),
            "duplicate native object id {}",
            item.id
        );
        ensure!(
            is_safe_relative_path(&item.relative_path),
            "unsafe native object path {}",
            item.relative_path
        );
        let decoded = decode_native_object(&item.bytes)?;
        ensure!(
            decoded.architecture == target.architecture
                && decoded.object_format == target.object_format
                && decoded.pointer_width_bits == target.pointer_width_bits
                && decoded.endianness == target.endianness,
            "native object {} differs from manifest target",
            item.id
        );
        native_objects.push(NativeObjectRecord {
            id: item.id,
            relative_path: item.relative_path,
            size_bytes: item.bytes.len() as u64,
            sha256: sha256_hex(&item.bytes),
            object_format: decoded.object_format,
            architecture: decoded.architecture,
            pointer_width_bits: decoded.pointer_width_bits,
            endianness: decoded.endianness,
            defined_symbols: decoded.defined_symbols,
            exported_function_symbols: decoded.exported_function_symbols,
            required_symbols: decoded.required_symbols,
        });
    }
    native_objects.sort_by(|a, b| a.id.cmp(&b.id));

    let mut portable_artifacts = Vec::new();
    let mut artifact_ids = BTreeSet::new();
    for item in input.portable_artifacts {
        ensure!(
            artifact_ids.insert(item.id.clone()),
            "duplicate portable artifact id {}",
            item.id
        );
        ensure!(
            !item.function_id.trim().is_empty(),
            "portable artifact function id is required"
        );
        ensure!(
            is_safe_relative_path(&item.relative_path),
            "unsafe portable artifact path {}",
            item.relative_path
        );
        verify_portable_artifact_identity(&item.bytes, &item.function_id, &item.function_name)
            .with_context(|| {
                format!("OGMB artifact {} has mismatched function identity", item.id)
            })?;
        portable_artifacts.push(PortableArtifactRecord {
            id: item.id,
            module_id: item.module_id,
            function_id: item.function_id,
            function_name: item.function_name,
            relative_path: item.relative_path,
            size_bytes: item.bytes.len() as u64,
            sha256: sha256_hex(&item.bytes),
            format: "ogma.ogmb".to_owned(),
            version: OGMB_FORMAT_VERSION.to_owned(),
        });
    }
    portable_artifacts.sort_by(|a, b| a.id.cmp(&b.id));

    let module_graph =
        resolve_module_graph(input.module_graph, &input.target_triple, input.runtime_abi)?;
    validate_runtime_component_profile(
        input.runtime_component_profile.as_ref(),
        &input.feature_flags,
        module_graph.native_provider_plan.is_some(),
        &module_graph,
    )?;
    let objects = native_objects
        .iter()
        .map(|item| (item.id.as_str(), item))
        .collect::<BTreeMap<_, _>>();
    let artifacts = portable_artifacts
        .iter()
        .map(|item| (item.id.as_str(), item))
        .collect::<BTreeMap<_, _>>();
    let mut functions = Vec::new();
    let mut function_ids = BTreeSet::new();
    for item in input.functions {
        ensure!(
            function_ids.insert((item.module_id.clone(), item.function_id.clone())),
            "duplicate module-local function selection {}::{}",
            item.module_id,
            item.function_id
        );
        let mut native_ineligibility_reasons = item.native_ineligibility_reasons.clone();
        native_ineligibility_reasons.sort();
        native_ineligibility_reasons.dedup();
        ensure!(
            item.native_candidate.is_none() || native_ineligibility_reasons.is_empty(),
            "function {} has both a native candidate and native ineligibility reasons",
            item.function_id
        );
        let portable = artifacts
            .get(item.portable_artifact_id.as_str())
            .with_context(|| {
                format!(
                    "function {} has no OGMB artifact {}",
                    item.function_id, item.portable_artifact_id
                )
            })?;
        ensure!(
            portable.module_id == item.module_id
                && portable.function_id == item.function_id
                && portable.function_name == item.function_name,
            "portable fallback belongs to a different module/function/name"
        );
        ensure!(
            is_sha256(&item.source_sha256),
            "invalid source SHA-256 for {}",
            item.function_id
        );
        let module_mode = *module_profiles
            .get(&item.module_id)
            .context("function module profile was not resolved")?;
        let (path, fallback_policy, reason) = select_path(
            module_mode,
            item.selection_override,
            item.native_candidate.as_ref(),
            item.profitability,
            &native_ineligibility_reasons,
            &objects,
            &item.portable_artifact_id,
        )?;
        functions.push(FunctionRecord {
            module_id: item.module_id,
            function_id: item.function_id,
            function_name: item.function_name,
            primary_path: path,
            portable_fallback_artifact_id: item.portable_artifact_id,
            fallback_policy,
            selection_reason: reason,
            profitability: item.profitability,
            native_ineligibility_reasons,
            source_uri: item.source_uri,
            source_sha256: item.source_sha256,
        });
    }
    functions.sort_by(|a, b| (&a.module_id, &a.function_id).cmp(&(&b.module_id, &b.function_id)));

    let mut module_records = module_profiles
        .into_iter()
        .map(|(module_id, profile_mode)| {
            let module_functions = functions
                .iter()
                .filter(|item| item.module_id == module_id)
                .collect::<Vec<_>>();
            let mut function_ids = module_functions
                .iter()
                .map(|item| item.function_id.clone())
                .collect::<Vec<_>>();
            let mut native_function_ids = module_functions
                .iter()
                .filter(|item| matches!(&item.primary_path, PrimaryExecutionPath::NativeAot { .. }))
                .map(|item| item.function_id.clone())
                .collect::<Vec<_>>();
            let mut portable_function_ids = module_functions
                .iter()
                .filter(|item| {
                    matches!(
                        &item.primary_path,
                        PrimaryExecutionPath::PortableInterpreter { .. }
                    )
                })
                .map(|item| item.function_id.clone())
                .collect::<Vec<_>>();
            function_ids.sort();
            native_function_ids.sort();
            portable_function_ids.sort();
            ModuleExecutionRecord {
                module_id,
                profile_mode,
                function_ids,
                native_function_ids,
                portable_function_ids,
            }
        })
        .collect::<Vec<_>>();
    module_records.sort_by(|a, b| a.module_id.cmp(&b.module_id));

    let mut native_module_entries = input.native_module_entries;
    native_module_entries
        .sort_by(|a, b| (&a.module_id, &a.export_name).cmp(&(&b.module_id, &b.export_name)));

    let backend = input.backend_candidate;
    let manifest = HybridManifest {
        format: HYBRID_ARTIFACT_FORMAT.to_owned(),
        version: HYBRID_ARTIFACT_VERSION.to_owned(),
        profile_mode: input.profile_mode,
        backend_candidate: backend,
        target,
        runtime_abi: input.runtime_abi,
        feature_flags: input.feature_flags,
        build: BuildRecord {
            compiler_revision: input.compiler_revision,
            required_runtime_revision: input.required_runtime_revision,
            core_ir_contract: CORE_IR_CONTRACT_VERSION.to_owned(),
            ogmb_format_version: OGMB_FORMAT_VERSION.to_owned(),
            backend_candidate: backend.map(BackendCandidate::id).map(str::to_owned),
            backend_toolchain: backend.map(BackendCandidate::toolchain).map(str::to_owned),
            production_backend_selected: false,
            native_root_protocol_version: NATIVE_ROOT_PROTOCOL_VERSION,
        },
        module_graph,
        runtime_component_profile: input.runtime_component_profile,
        native_objects,
        native_module_entries,
        portable_artifacts,
        modules: module_records,
        functions,
    };
    manifest.validate_contract()?;
    Ok(manifest)
}

fn select_path(
    mode: ProfileMode,
    selection_override: SelectionOverride,
    candidate: Option<&NativeEntryCandidate>,
    profitability: Option<ProfitabilityEvidence>,
    native_ineligibility_reasons: &[String],
    objects: &BTreeMap<&str, &NativeObjectRecord>,
    portable_id: &str,
) -> Result<(PrimaryExecutionPath, FallbackPolicy, String)> {
    if mode == ProfileMode::InterpreterOnly {
        return Ok((
            PrimaryExecutionPath::PortableInterpreter {
                artifact_id: portable_id.to_owned(),
            },
            FallbackPolicy::PortableOnly,
            "profile.interpreter_only".to_owned(),
        ));
    }
    if selection_override == SelectionOverride::ForceNativeCandidate {
        ensure!(
            mode == ProfileMode::HybridCandidate,
            "ForceNativeCandidate is forbidden in interpreter-only profile"
        );
        ensure!(
            native_ineligibility_reasons.is_empty(),
            "ForceNativeCandidate cannot override native lowering ineligibility: {native_ineligibility_reasons:?}"
        );
        let candidate =
            candidate.context("ForceNativeCandidate requires a native-eligible function")?;
        let object = objects
            .get(candidate.object_id.as_str())
            .with_context(|| format!("missing native object {}", candidate.object_id))?;
        ensure!(
            object.exported_function_symbols.contains(&candidate.symbol),
            "native function symbol {} is not exported from object {}",
            candidate.symbol,
            candidate.object_id
        );
        ensure!(
            !candidate.calling_convention.trim().is_empty()
                && is_versioned_signature(&candidate.signature),
            "native calling convention and versioned signature required"
        );
        return Ok((
            PrimaryExecutionPath::NativeAot {
                object_id: candidate.object_id.clone(),
                symbol: candidate.symbol.clone(),
                calling_convention: candidate.calling_convention.clone(),
                signature: candidate.signature.clone(),
            },
            FallbackPolicy::PortableOnGuardFailure,
            "override.force_native_candidate_diagnostic_only".to_owned(),
        ));
    }
    let portable = |reason: &str| {
        Ok((
            PrimaryExecutionPath::PortableInterpreter {
                artifact_id: portable_id.to_owned(),
            },
            FallbackPolicy::PortableOnly,
            reason.to_owned(),
        ))
    };
    if selection_override == SelectionOverride::ForceInterpreter {
        return portable("override.force_interpreter");
    }
    let Some(candidate) = candidate else {
        let reason = if native_ineligibility_reasons.is_empty() {
            "native.ineligible_or_unsupported".to_owned()
        } else {
            format!(
                "native.ineligible.{}",
                native_ineligibility_reasons.join(",")
            )
        };
        return portable(&reason);
    };
    let Some(evidence) = profitability else {
        return portable("profitability.profile_missing");
    };
    if !evidence.is_profitable() {
        return portable("profitability.below_break_even_or_no_saving");
    }
    let object = objects
        .get(candidate.object_id.as_str())
        .with_context(|| format!("missing native object {}", candidate.object_id))?;
    ensure!(
        object.exported_function_symbols.contains(&candidate.symbol),
        "native function symbol {} absent from object {}",
        candidate.symbol,
        candidate.object_id
    );
    ensure!(
        !candidate.calling_convention.trim().is_empty()
            && is_versioned_signature(&candidate.signature),
        "native calling convention and versioned signature required"
    );
    Ok((
        PrimaryExecutionPath::NativeAot {
            object_id: candidate.object_id.clone(),
            symbol: candidate.symbol.clone(),
            calling_convention: candidate.calling_convention.clone(),
            signature: candidate.signature.clone(),
        },
        FallbackPolicy::PortableOnGuardFailure,
        "profitability.break_even_reached".to_owned(),
    ))
}

fn normalize_module_references(references: Vec<ModuleReference>) -> Vec<ModuleReference> {
    let mut merged = BTreeMap::<(String, String), BTreeSet<String>>::new();
    for reference in references {
        merged
            .entry((reference.from, reference.specifier))
            .or_default()
            .extend(reference.imported_names);
    }
    merged
        .into_iter()
        .map(|((from, specifier), imported_names)| ModuleReference {
            from,
            specifier,
            imported_names,
        })
        .collect()
}

/// Resolves the authoritative Host Module, capability, feature and Native Provider
/// closure for a target-specific application dependency plan.
///
/// This is the same resolver used by OGM-68 manifest construction. Build planners may
/// call it before native linking is available to inspect a deterministic dependency plan;
/// an executable application must still link/register the corresponding host modules.
pub fn resolve_module_graph(
    input: ModuleGraphInput,
    target_triple: &str,
    runtime_abi: RuntimeAbiRecord,
) -> Result<ModuleGraphRecord> {
    let mut catalogue = BTreeMap::new();
    for module in input.modules {
        ensure!(
            !module.specifier.trim().is_empty() && !module.version.trim().is_empty(),
            "module specifier/version is required"
        );
        ensure!(
            (module.kind == HostModuleKind::NodeCompatibility) == module.node_profile.is_some(),
            "Node profile metadata mismatch for {}",
            module.specifier
        );
        ensure!(
            catalogue.insert(module.specifier.clone(), module).is_none(),
            "duplicate module specifier"
        );
    }
    let mut roots = input.roots;
    for reference in input
        .runtime_imports
        .iter()
        .chain(input.native_module_references.iter())
    {
        ensure!(
            !reference.from.trim().is_empty() && !reference.specifier.trim().is_empty(),
            "module reference has an empty endpoint"
        );
        if reference.from == APPLICATION_MODULE_SENTINEL {
            roots.insert(reference.specifier.clone());
        }
    }
    let mut included = BTreeSet::new();
    let mut visiting = BTreeSet::new();
    for root in &roots {
        visit_module(root, &catalogue, &mut visiting, &mut included)?;
    }

    for reference in input
        .runtime_imports
        .iter()
        .chain(input.native_module_references.iter())
    {
        if reference.from != APPLICATION_MODULE_SENTINEL {
            ensure!(
                included.contains(&reference.from),
                "module reference source {} is stripped",
                reference.from
            );
        }
        let target = catalogue
            .get(&reference.specifier)
            .context("referenced module absent")?;
        ensure!(
            included.contains(&reference.specifier),
            "referenced module {} was stripped",
            reference.specifier
        );
        if !reference.imported_names.is_empty() {
            let missing = reference
                .imported_names
                .difference(&target.exports)
                .cloned()
                .collect::<Vec<_>>();
            ensure!(
                missing.is_empty(),
                "module {} does not export required names {missing:?}",
                reference.specifier
            );
        }
    }

    let mut required_features = BTreeSet::new();
    let mut required_capabilities = BTreeSet::new();
    let mut required_native_services = BTreeSet::new();
    for specifier in &included {
        let module = catalogue.get(specifier).expect("included module exists");
        required_features.extend(module.required_features.iter().cloned());
        required_capabilities.extend(module.required_capabilities.iter().cloned());
        for requirement in &module.native_requirements {
            ensure!(
                is_native_service_id(requirement),
                "production Host Module {} has invalid logical Native requirement ID {}",
                module.specifier,
                requirement
            );
        }
        required_native_services.extend(module.native_requirements.iter().cloned());
    }
    let missing_features = required_features
        .difference(&input.enabled_features)
        .cloned()
        .collect::<Vec<_>>();
    ensure!(
        missing_features.is_empty(),
        "required features are disabled: {missing_features:?}"
    );
    let missing_capabilities = required_capabilities
        .difference(&input.granted_capabilities)
        .cloned()
        .collect::<Vec<_>>();
    ensure!(
        missing_capabilities.is_empty(),
        "required capabilities are not granted: {missing_capabilities:?}"
    );
    let missing_native_allowlist = required_native_services
        .difference(&input.enabled_native_requirements)
        .cloned()
        .collect::<Vec<_>>();
    ensure!(
        missing_native_allowlist.is_empty(),
        "logical Native requirements are not enabled by the Host Module profile: {missing_native_allowlist:?}"
    );
    let native_provider_plan = match input.native_provider_plan {
        Some(plan) => {
            ensure!(
                plan.target_triple() == target_triple,
                "Native Provider plan target {} does not match application target {target_triple}",
                plan.target_triple()
            );
            ensure!(
                plan.runtime_abi_major() == runtime_abi.major
                    && plan.runtime_abi_minor() >= runtime_abi.minimum_minor,
                "Native Provider plan ABI {}.{} does not satisfy application Runtime ABI {}.{}+",
                plan.runtime_abi_major(),
                plan.runtime_abi_minor(),
                runtime_abi.major,
                runtime_abi.minimum_minor
            );
            let plan_roots = plan
                .root_requirements()
                .iter()
                .cloned()
                .collect::<BTreeSet<_>>();
            ensure!(
                plan_roots == required_native_services,
                "Native Provider plan root requirements differ from retained Host Module requirements"
            );
            Some(native_provider_plan_record(&plan))
        }
        None => {
            ensure!(
                required_native_services.is_empty(),
                "required native services need a resolved Native Provider plan: {required_native_services:?}"
            );
            None
        }
    };

    let included_modules = included
        .iter()
        .map(|id| catalogue.get(id).expect("module exists").clone())
        .collect();
    let stripped_modules = catalogue
        .keys()
        .filter(|id| !included.contains(*id))
        .cloned()
        .collect();
    let runtime_imports = normalize_module_references(input.runtime_imports);
    let native_module_references = normalize_module_references(input.native_module_references);
    Ok(ModuleGraphRecord {
        roots,
        included_modules,
        stripped_modules,
        runtime_imports,
        native_module_references,
        required_features,
        required_capabilities,
        required_native_services,
        enabled_native_requirements: input.enabled_native_requirements,
        native_provider_plan,
    })
}

fn native_provider_plan_record(plan: &NativeProviderBuildPlan) -> NativeProviderPlanRecord {
    let providers = plan
        .providers()
        .iter()
        .map(|provider| NativeProviderRecord {
            provider_id: provider.provider_id.clone(),
            version: provider.version.clone(),
            abi_major: provider.abi_major,
            minimum_abi_minor: provider.minimum_abi_minor,
            maximum_abi_minor: provider.maximum_abi_minor,
            supported_targets: provider.supported_targets.clone(),
            provides: provider.provides.clone(),
            requires: provider.requires.clone(),
            required_cargo_features: provider.required_cargo_features.clone(),
            cargo_package_id: provider.cargo.package_id.clone(),
            cargo_package_name: provider.cargo.package_name.clone(),
            cargo_package_version: provider.cargo.version.clone(),
            cargo_source: provider.cargo.source.clone(),
            cargo_enabled_features: provider.cargo.enabled_features.clone(),
            cargo_target_name: provider.cargo_target_name.clone(),
            artifact_crate_types: provider.artifact_crate_types.clone(),
        })
        .collect::<Vec<_>>();
    let requirement_mappings = plan
        .mappings()
        .iter()
        .map(|mapping| NativeRequirementProviderRecord {
            requirement_id: mapping.requirement_id.clone(),
            provider_id: mapping.provider_id.clone(),
        })
        .collect::<Vec<_>>();
    let native_artifacts = plan
        .providers()
        .iter()
        .map(|provider| NativeProviderArtifactRecord {
            provider_id: provider.provider_id.clone(),
            cargo_package_id: provider.cargo.package_id.clone(),
            cargo_target_name: provider.cargo_target_name.clone(),
            crate_types: provider.artifact_crate_types.clone(),
            required_features: provider.required_cargo_features.clone(),
        })
        .collect::<Vec<_>>();
    NativeProviderPlanRecord {
        version: NATIVE_PROVIDER_DESCRIPTOR_VERSION,
        target_triple: plan.target_triple().to_owned(),
        runtime_abi_major: plan.runtime_abi_major(),
        runtime_abi_minor: plan.runtime_abi_minor(),
        root_requirements: plan.root_requirements().iter().cloned().collect(),
        requirement_mappings,
        providers,
        native_artifacts,
    }
}

fn validate_native_provider_plan(
    module_graph: &ModuleGraphRecord,
    runtime_abi: RuntimeAbiRecord,
) -> Result<()> {
    ensure!(
        module_graph
            .required_native_services
            .is_subset(&module_graph.enabled_native_requirements),
        "manifest Host Module profile allow-list omits a required logical Native service"
    );
    let Some(plan) = &module_graph.native_provider_plan else {
        ensure!(
            module_graph.required_native_services.is_empty(),
            "manifest omits the Native Provider plan for required services"
        );
        return Ok(());
    };
    ensure!(
        plan.version == NATIVE_PROVIDER_DESCRIPTOR_VERSION,
        "unsupported Native Provider plan version"
    );
    ensure!(
        !plan.target_triple.trim().is_empty() && plan.target_triple != "portable",
        "Native Provider plan must record a concrete Rust target triple"
    );
    ensure!(
        plan.runtime_abi_major == runtime_abi.major
            && plan.runtime_abi_minor >= runtime_abi.minimum_minor,
        "Native Provider plan ABI is incompatible with the manifest Runtime ABI"
    );
    ensure!(
        plan.root_requirements == module_graph.required_native_services,
        "Native Provider plan root requirements differ from the retained Host Module closure"
    );
    ensure!(
        plan.requirement_mappings
            .windows(2)
            .all(|pair| { pair[0].requirement_id < pair[1].requirement_id }),
        "Native Provider requirement mappings are not in canonical order"
    );
    ensure!(
        plan.providers
            .windows(2)
            .all(|pair| pair[0].provider_id < pair[1].provider_id),
        "Native Provider records are not in canonical provider-ID order"
    );
    ensure!(
        plan.native_artifacts
            .windows(2)
            .all(|pair| { pair[0].provider_id < pair[1].provider_id }),
        "Native Provider artifacts are not in canonical provider-ID order"
    );

    let providers = plan
        .providers
        .iter()
        .map(|provider| (provider.provider_id.as_str(), provider))
        .collect::<BTreeMap<_, _>>();
    ensure!(
        providers.len() == plan.providers.len(),
        "Native Provider plan contains duplicate provider IDs"
    );
    let mut mapped_requirements = BTreeSet::new();
    let mut mapping_by_requirement = BTreeMap::new();
    for mapping in &plan.requirement_mappings {
        ensure!(
            is_native_service_id(&mapping.requirement_id)
                && mapped_requirements.insert(mapping.requirement_id.as_str()),
            "Native Provider plan contains an invalid or duplicate requirement mapping"
        );
        ensure!(
            providers.contains_key(mapping.provider_id.as_str()),
            "Native Provider mapping references missing provider {}",
            mapping.provider_id
        );
        mapping_by_requirement.insert(
            mapping.requirement_id.as_str(),
            mapping.provider_id.as_str(),
        );
    }

    // Recompute the logical closure from the retained Host Module roots. A manifest is
    // untrusted input: it must not smuggle unrelated providers into the native artifact set.
    // Iterative DFS also rejects cycles and enforces the resolver's depth/closure limits.
    ensure!(
        plan.root_requirements.len() <= MAX_NATIVE_PROVIDER_CLOSURE
            && plan.requirement_mappings.len() <= MAX_NATIVE_PROVIDER_CLOSURE
            && plan.providers.len() <= MAX_NATIVE_PROVIDER_CLOSURE,
        "Native Provider plan exceeds the supported closure size"
    );
    let mut expected_requirements = BTreeSet::new();
    let mut expected_providers = BTreeSet::new();
    let mut active_requirements = BTreeSet::new();
    let mut visited_requirements = BTreeSet::new();
    let mut pending = plan
        .root_requirements
        .iter()
        .rev()
        .map(|requirement| (requirement.as_str(), false, 0_usize))
        .collect::<Vec<_>>();
    while let Some((requirement, exiting, depth)) = pending.pop() {
        if exiting {
            active_requirements.remove(requirement);
            visited_requirements.insert(requirement);
            continue;
        }
        if visited_requirements.contains(requirement) {
            continue;
        }
        ensure!(
            depth < MAX_NATIVE_PROVIDER_DEPTH,
            "Native Provider plan exceeds the supported dependency depth"
        );
        ensure!(
            active_requirements.insert(requirement),
            "Native Provider plan contains a dependency cycle through {requirement}"
        );
        expected_requirements.insert(requirement);
        let provider_id = mapping_by_requirement.get(requirement).with_context(|| {
            format!("Native Provider plan omits requirement {requirement} from its closure")
        })?;
        let provider = providers.get(provider_id).with_context(|| {
            format!("Native Provider mapping references unknown provider {provider_id}")
        })?;
        ensure!(
            provider.provides.contains(requirement),
            "Native Provider {} is mapped to requirement {} that it does not implement",
            provider.provider_id,
            requirement
        );
        expected_providers.insert(*provider_id);
        pending.push((requirement, true, depth));
        pending.extend(
            provider
                .requires
                .iter()
                .rev()
                .map(|dependency| (dependency.as_str(), false, depth + 1)),
        );
    }
    ensure!(
        expected_requirements == mapped_requirements,
        "Native Provider plan contains requirements outside the root/transitive closure"
    );
    ensure!(
        expected_providers == providers.keys().copied().collect(),
        "Native Provider plan contains providers outside the root/transitive closure"
    );

    let mut linked_library_targets = BTreeSet::new();
    for provider in &plan.providers {
        ensure!(
            linked_library_targets.insert((
                provider.cargo_package_id.as_str(),
                provider.cargo_target_name.as_str(),
            )),
            "Multiple Native Providers select the same Cargo package/library target"
        );
        let descriptor = NativeProviderDescriptorV1::new(
            provider.provider_id.clone(),
            provider.version.clone(),
            provider.abi_major,
            provider.minimum_abi_minor,
            provider.maximum_abi_minor,
            provider.supported_targets.clone(),
            provider.provides.clone(),
            provider.requires.clone(),
            provider.cargo_package_id.clone(),
            provider.cargo_target_name.clone(),
            provider.required_cargo_features.clone(),
        );
        descriptor.validate().with_context(|| {
            format!(
                "Native Provider {} descriptor is invalid",
                provider.provider_id
            )
        })?;
        ensure!(
            provider.supported_targets.contains(&plan.target_triple)
                && provider.abi_major == plan.runtime_abi_major
                && provider.minimum_abi_minor <= plan.runtime_abi_minor
                && provider.maximum_abi_minor >= plan.runtime_abi_minor
                && !provider.cargo_package_name.trim().is_empty()
                && !provider.cargo_package_version.trim().is_empty()
                && (provider.artifact_crate_types.contains("lib")
                    || provider.artifact_crate_types.contains("staticlib"))
                && provider
                    .required_cargo_features
                    .is_subset(&provider.cargo_enabled_features),
            "Native Provider {} has incompatible ABI, target or Cargo provenance",
            provider.provider_id
        );
        let mapped_by_provider = plan
            .requirement_mappings
            .iter()
            .filter(|mapping| mapping.provider_id == provider.provider_id)
            .map(|mapping| mapping.requirement_id.as_str())
            .collect::<BTreeSet<_>>();
        ensure!(
            mapped_by_provider
                .iter()
                .all(|requirement| provider.provides.contains(*requirement))
                && provider
                    .requires
                    .iter()
                    .all(|requirement| mapped_requirements.contains(requirement.as_str())),
            "Native Provider {} mappings omit a provided or transitive requirement",
            provider.provider_id
        );
    }
    ensure!(
        plan.native_artifacts.len() == plan.providers.len(),
        "Native Provider artifact inventory does not match selected providers"
    );
    for (artifact, provider) in plan.native_artifacts.iter().zip(&plan.providers) {
        ensure!(
            artifact.provider_id == provider.provider_id
                && artifact.cargo_package_id == provider.cargo_package_id
                && artifact.cargo_target_name == provider.cargo_target_name
                && artifact.crate_types == provider.artifact_crate_types
                && artifact.required_features == provider.required_cargo_features,
            "Native Provider artifact provenance differs from provider {}",
            provider.provider_id
        );
    }
    Ok(())
}

fn validate_runtime_component_profile(
    profile: Option<&RuntimeComponentProfileRecord>,
    manifest_features: &BTreeSet<String>,
    has_native_provider_plan: bool,
    module_graph: &ModuleGraphRecord,
) -> Result<()> {
    let Some(profile) = profile else {
        ensure!(
            !has_native_provider_plan,
            "Native Provider plan requires a validated OGM-28 runtime-component profile snapshot"
        );
        return Ok(());
    };
    ensure!(
        !profile.profile_id.trim().is_empty()
            && matches!(
                profile.build_mode.as_str(),
                "debug" | "development" | "release"
            )
            && matches!(
                profile.execution_backend.as_str(),
                "portable-interpreter" | "hybrid-native"
            )
            && matches!(profile.host_compatibility.as_str(), "none" | "node"),
        "runtime-component profile identity or mode is invalid"
    );
    ensure!(
        profile.report_sha256.len() == 64
            && profile
                .report_sha256
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase()),
        "runtime-component profile report digest is invalid"
    );
    ensure!(
        profile
            .included_components
            .iter()
            .all(|component| !component.trim().is_empty())
            && profile
                .stripped_components
                .iter()
                .all(|component| !component.trim().is_empty())
            && profile
                .feature_flags
                .iter()
                .all(|feature| !feature.trim().is_empty()),
        "runtime-component profile contains empty component or feature IDs"
    );
    ensure!(
        profile
            .included_components
            .is_disjoint(&profile.stripped_components),
        "runtime-component profile both includes and strips a component"
    );
    ensure!(
        profile.feature_flags.is_subset(manifest_features),
        "manifest feature flags omit flags from the validated runtime-component profile"
    );
    if has_native_provider_plan {
        ensure!(
            profile.included_components.contains("host-abi")
                && profile.included_components.contains("host-module-registry")
                && profile.feature_flags.contains("runtime.host-abi")
                && profile.feature_flags.contains("runtime.host-modules"),
            "Native Provider plan requires host-abi and host-module-registry in the runtime-component profile"
        );
        ensure!(
            !profile.stripped_components.contains("host-abi")
                && !profile.stripped_components.contains("host-module-registry"),
            "runtime-component profile strips required Host Integration components"
        );
    }
    if module_graph
        .included_modules
        .iter()
        .any(|module| module.node_profile.is_some())
    {
        ensure!(
            profile.host_compatibility == "node"
                && profile.included_components.contains("node-module-resolver")
                && profile.included_components.contains("node-compat-api"),
            "Node Host Module closure is incompatible with the selected runtime-component profile"
        );
    }
    Ok(())
}

fn visit_module(
    specifier: &str,
    catalogue: &BTreeMap<String, HostModuleDefinition>,
    visiting: &mut BTreeSet<String>,
    included: &mut BTreeSet<String>,
) -> Result<()> {
    let mut stack = vec![(specifier.to_owned(), false, None::<String>)];
    while let Some((current, exiting, parent)) = stack.pop() {
        if exiting {
            visiting.remove(&current);
            included.insert(current);
            continue;
        }
        if included.contains(&current) {
            continue;
        }
        let module = catalogue
            .get(&current)
            .with_context(|| match parent.as_deref() {
                Some(parent) => format!("dependency of module {parent}: missing module {current}"),
                None => format!("required module {current} missing from resolved graph"),
            })?;
        ensure!(
            visiting.insert(current.clone()),
            "module dependency cycle at {current}"
        );
        stack.push((current.clone(), true, None));
        for dependency in module.dependencies.iter().rev() {
            ensure!(
                !visiting.contains(dependency),
                "module dependency cycle at {dependency}"
            );
            if !included.contains(dependency) {
                stack.push((dependency.clone(), false, Some(current.clone())));
            }
        }
    }
    Ok(())
}

fn validate_module_roots_and_closure(
    roots: &BTreeSet<String>,
    modules: &BTreeMap<&str, &HostModuleDefinition>,
) -> Result<()> {
    for root in roots {
        ensure!(
            modules.contains_key(root.as_str()),
            "application root {root} is missing from the retained module graph"
        );
    }
    let mut reachable = BTreeSet::new();
    let mut pending = roots.iter().cloned().collect::<Vec<_>>();
    while let Some(specifier) = pending.pop() {
        if !reachable.insert(specifier.clone()) {
            continue;
        }
        let module = modules.get(specifier.as_str()).with_context(|| {
            format!("application root closure references missing module {specifier}")
        })?;
        pending.extend(module.dependencies.iter().cloned());
    }
    ensure!(
        reachable.len() == modules.len(),
        "retained module graph contains modules not reachable from an application root"
    );
    Ok(())
}

fn validate_module_dependency_cycles(
    modules: &BTreeMap<&str, &HostModuleDefinition>,
) -> Result<()> {
    let mut completed = BTreeSet::<String>::new();
    for root in modules.keys() {
        if completed.contains(*root) {
            continue;
        }
        let mut visiting = BTreeSet::<String>::new();
        let mut stack = vec![(root.to_string(), false)];
        while let Some((specifier, exiting)) = stack.pop() {
            if exiting {
                visiting.remove(&specifier);
                completed.insert(specifier);
                continue;
            }
            if completed.contains(&specifier) {
                continue;
            }
            ensure!(
                visiting.insert(specifier.clone()),
                "module dependency cycle at {specifier}"
            );
            let module = modules
                .get(specifier.as_str())
                .with_context(|| format!("missing module {specifier} in retained graph"))?;
            stack.push((specifier, true));
            for dependency in module.dependencies.iter().rev() {
                ensure!(
                    !visiting.contains(dependency),
                    "module dependency cycle at {dependency}"
                );
                if !completed.contains(dependency) {
                    stack.push((dependency.clone(), false));
                }
            }
        }
    }
    Ok(())
}

fn validate_module_graph_record(graph: &ModuleGraphRecord) -> Result<()> {
    let modules = graph
        .included_modules
        .iter()
        .map(|item| (item.specifier.as_str(), item))
        .collect::<BTreeMap<_, _>>();
    ensure!(
        modules.len() == graph.included_modules.len(),
        "duplicate module in retained closure"
    );
    ensure!(
        graph
            .included_modules
            .windows(2)
            .all(|pair| pair[0].specifier < pair[1].specifier),
        "included modules are not in canonical order"
    );
    ensure!(
        graph
            .stripped_modules
            .windows(2)
            .all(|pair| pair[0] < pair[1]),
        "stripped modules are not in canonical order"
    );
    ensure!(
        graph
            .stripped_modules
            .iter()
            .all(|item| !modules.contains_key(item.as_str())),
        "a module cannot be both retained and stripped"
    );
    validate_module_roots_and_closure(&graph.roots, &modules)?;
    validate_module_dependency_cycles(&modules)?;
    ensure!(
        graph
            .runtime_imports
            .windows(2)
            .all(|pair| (&pair[0].from, &pair[0].specifier) < (&pair[1].from, &pair[1].specifier)),
        "runtime module references are duplicated or not in canonical order"
    );
    ensure!(
        graph
            .native_module_references
            .windows(2)
            .all(|pair| (&pair[0].from, &pair[0].specifier) < (&pair[1].from, &pair[1].specifier)),
        "native module references are duplicated or not in canonical order"
    );
    let mut features = BTreeSet::new();
    let mut capabilities = BTreeSet::new();
    let mut native = BTreeSet::new();
    let builtin_registry = BuiltinRegistry::initial();
    for module in &graph.included_modules {
        ensure!(
            module.specifier != APPLICATION_MODULE_SENTINEL,
            "retained host module cannot use the reserved application source sentinel"
        );
        ensure!(
            !module.specifier.trim().is_empty() && !module.version.trim().is_empty(),
            "retained host module specifier/version cannot be empty"
        );
        ensure!(
            module
                .dependencies
                .iter()
                .all(|item| !item.trim().is_empty()),
            "retained module {} has an empty dependency specifier",
            module.specifier
        );
        ensure!(
            module
                .required_features
                .iter()
                .all(|item| !item.trim().is_empty())
                && module
                    .required_capabilities
                    .iter()
                    .all(|item| !item.trim().is_empty()),
            "retained module {} has an empty feature/capability identifier",
            module.specifier
        );
        for dependency in &module.dependencies {
            ensure!(
                modules.contains_key(dependency.as_str()),
                "module {} has stripped dependency {}",
                module.specifier,
                dependency
            );
        }
        match (&module.kind, &module.node_profile) {
            (HostModuleKind::Host, None) => {
                ensure!(
                    !module.specifier.starts_with("node:")
                        && builtin_registry.resolve(&module.specifier).is_none(),
                    "Node builtin {} must use the canonical NodeCompatibility module record",
                    module.specifier
                );
                ensure!(
                    module
                        .required_capabilities
                        .iter()
                        .all(|item| is_host_capability_id(item)),
                    "host module {} encodes a native service as a host capability",
                    module.specifier
                );
                ensure!(
                    module
                        .native_requirements
                        .iter()
                        .all(|item| is_native_service_id(item)),
                    "host module {} has a native service outside the native.* namespace",
                    module.specifier
                );
            }
            (HostModuleKind::NodeCompatibility, Some(profile)) => {
                ensure!(
                    !profile.profile_version.trim().is_empty()
                        && profile.profile_version == module.version
                        && !profile.node_reference_version.trim().is_empty(),
                    "Node compatibility module {} has invalid profile versions",
                    module.specifier
                );
                ensure!(
                    !profile.selected_exports.is_empty()
                        && profile
                            .selected_exports
                            .windows(2)
                            .all(|pair| pair[0].name < pair[1].name),
                    "Node compatibility module {} has missing or unordered selected exports",
                    module.specifier
                );
                let selected = profile
                    .selected_exports
                    .iter()
                    .map(|item| item.name.clone())
                    .collect::<BTreeSet<_>>();
                ensure!(
                    selected.len() == profile.selected_exports.len() && selected == module.exports,
                    "Node compatibility module {} export inventory is inconsistent",
                    module.specifier
                );
                let mut node_capabilities = BTreeSet::new();
                let mut node_native = BTreeSet::new();
                for export in &profile.selected_exports {
                    ensure!(
                        matches!(
                            export.owner.as_str(),
                            "resolver" | "node_base" | "node_host"
                        ),
                        "Node export {} has an unknown owner",
                        export.name
                    );
                    ensure!(
                        matches!(
                            export.implementation_status.as_str(),
                            "supported" | "partial"
                        ),
                        "Node export {} is not implemented in the selected profile",
                        export.name
                    );
                    ensure!(
                        export.availability == "available",
                        "Node export {} is not registered in the selected host",
                        export.name
                    );
                    if let Some(capability) = &export.required_capability {
                        ensure!(
                            !capability.starts_with("native."),
                            "native service IDs must not be encoded as host capabilities"
                        );
                        node_capabilities.insert(capability.clone());
                    }
                    if let Some(requirement) = &export.native_requirement {
                        ensure!(
                            is_native_service_id(requirement),
                            "Node native requirements must use a non-empty native.* service ID"
                        );
                        node_native.insert(requirement.clone());
                    }
                }
                ensure!(
                    node_capabilities == module.required_capabilities,
                    "Node module capability metadata is inconsistent"
                );
                ensure!(
                    node_native == module.native_requirements,
                    "Node module native-service metadata is inconsistent"
                );
                let selected_exports = profile
                    .selected_exports
                    .iter()
                    .map(|item| item.name.clone())
                    .collect::<Vec<_>>();
                let canonical = node_module_definition(
                    &builtin_registry,
                    &module.specifier,
                    &selected_exports,
                )
                .with_context(|| {
                    format!(
                        "Node module {} is absent from the canonical compatibility registry",
                        module.specifier
                    )
                })?;
                ensure!(
                    module.specifier == canonical.specifier
                        && module.version == canonical.version
                        && module.dependencies == canonical.dependencies
                        && module.exports == canonical.exports
                        && module.required_features == canonical.required_features
                        && module.required_capabilities == canonical.required_capabilities
                        && module.native_requirements == canonical.native_requirements
                        && module.node_profile == canonical.node_profile,
                    "Node module {} metadata does not match the canonical compatibility registry",
                    module.specifier
                );
            }
            _ => anyhow::bail!(
                "module {} has inconsistent host/Node profile metadata",
                module.specifier
            ),
        }
        features.extend(module.required_features.iter().cloned());
        capabilities.extend(module.required_capabilities.iter().cloned());
        native.extend(module.native_requirements.iter().cloned());
    }
    ensure!(
        features == graph.required_features,
        "module graph feature requirements are inconsistent"
    );
    ensure!(
        capabilities == graph.required_capabilities,
        "module graph capability requirements are inconsistent"
    );
    ensure!(
        native == graph.required_native_services,
        "module graph native-service requirements are inconsistent"
    );
    let application_roots = graph
        .runtime_imports
        .iter()
        .chain(graph.native_module_references.iter())
        .filter(|reference| reference.from == APPLICATION_MODULE_SENTINEL)
        .map(|reference| reference.specifier.clone())
        .collect::<BTreeSet<_>>();
    ensure!(
        application_roots.is_subset(&graph.roots),
        "module graph roots omit one or more application-level imports"
    );
    for reference in graph
        .runtime_imports
        .iter()
        .chain(graph.native_module_references.iter())
    {
        ensure!(
            !reference.from.trim().is_empty() && !reference.specifier.trim().is_empty(),
            "module references cannot contain empty endpoints"
        );
        if reference.from != APPLICATION_MODULE_SENTINEL {
            ensure!(
                modules.contains_key(reference.from.as_str()),
                "module reference source {} is stripped",
                reference.from
            );
        }
        let target = modules.get(reference.specifier.as_str()).with_context(|| {
            format!(
                "module reference target {} is stripped",
                reference.specifier
            )
        })?;
        ensure!(
            reference.imported_names.is_subset(&target.exports),
            "module reference to {} requires an unavailable export",
            reference.specifier
        );
        if reference.from != APPLICATION_MODULE_SENTINEL {
            let source = modules
                .get(reference.from.as_str())
                .context("module reference source disappeared during validation")?;
            ensure!(
                source.dependencies.contains(&reference.specifier),
                "module reference {} -> {} is absent from the declared dependency graph",
                reference.from,
                reference.specifier
            );
        }
    }
    Ok(())
}

struct DecodedObject {
    object_format: String,
    architecture: String,
    pointer_width_bits: u8,
    endianness: String,
    defined_symbols: BTreeSet<String>,
    exported_function_symbols: BTreeSet<String>,
    required_symbols: BTreeSet<String>,
}

fn decode_native_object(bytes: &[u8]) -> Result<DecodedObject> {
    let object = object::File::parse(bytes).context("parse native object")?;
    ensure!(
        object.kind() == object::ObjectKind::Relocatable,
        "native artifact must be a relocatable object file"
    );
    let defined_symbols = object
        .symbols()
        .filter(|item| !item.is_undefined())
        .filter_map(|item| item.name().ok())
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect::<BTreeSet<_>>();
    let exported_function_symbols = object
        .symbols()
        .filter(|item| {
            !item.is_undefined() && item.is_global() && item.kind() == object::SymbolKind::Text
        })
        .filter_map(|item| item.name().ok())
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect::<BTreeSet<_>>();
    let required_symbols = object
        .symbols()
        .filter(|item| item.is_undefined())
        .filter_map(|item| item.name().ok())
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect::<BTreeSet<_>>();
    ensure!(
        !defined_symbols.is_empty(),
        "native object contains no defined symbols"
    );
    ensure!(
        !exported_function_symbols.is_empty(),
        "native object contains no exported function symbols"
    );
    Ok(DecodedObject {
        object_format: format!("{:?}", object.format()),
        architecture: format!("{:?}", object.architecture()),
        pointer_width_bits: if object.is_64() { 64 } else { 32 },
        endianness: if object.is_little_endian() {
            "little"
        } else {
            "big"
        }
        .to_owned(),
        defined_symbols,
        exported_function_symbols,
        required_symbols,
    })
}

fn verify_portable_artifact_identity(
    bytes: &[u8],
    expected_function_id: &str,
    expected_function_name: &str,
) -> Result<()> {
    let verified = verify_register_artifact_from_manifest(bytes).map_err(|diagnostics| {
        anyhow::anyhow!("OGMB verifier rejected artifact: {diagnostics:?}")
    })?;
    let function = verified
        .manifest
        .pointer("/metadata/function")
        .context("OGMB metadata omits the compiled function identity")?;
    let actual_id = function
        .get("id")
        .and_then(|item| item.as_str())
        .context("OGMB metadata function id is missing or not a string")?;
    let actual_name = function
        .get("name")
        .and_then(|item| item.as_str())
        .context("OGMB metadata function name is missing or not a string")?;
    ensure!(
        actual_id == expected_function_id,
        "OGMB function id {actual_id:?} does not match manifest function id {expected_function_id:?}"
    );
    ensure!(
        actual_name == expected_function_name,
        "OGMB function name {actual_name:?} does not match manifest function name {expected_function_name:?}"
    );
    Ok(())
}

fn is_versioned_signature(value: &str) -> bool {
    let Some((prefix, version)) = value.rsplit_once(".v") else {
        return false;
    };
    !prefix.trim().is_empty()
        && value.trim() == value
        && !version.is_empty()
        && version.bytes().all(|item| item.is_ascii_digit())
        && version.parse::<u32>().is_ok_and(|item| item > 0)
}

fn resolve_artifact_path(root: &Path, relative_path: &str) -> Result<PathBuf> {
    ensure!(
        is_safe_relative_path(relative_path),
        "unsafe artifact path {relative_path}"
    );
    let path = root.join(relative_path);
    let canonical = path
        .canonicalize()
        .with_context(|| format!("canonicalize artifact path {}", path.display()))?;
    ensure!(
        canonical.starts_with(root),
        "artifact path escapes manifest directory: {relative_path}"
    );
    Ok(canonical)
}

fn is_safe_relative_path(value: &str) -> bool {
    if value.is_empty() || value.contains('\0') || value.contains('\\') || value.contains(':') {
        return false;
    }
    let path = Path::new(value);
    !path.is_absolute()
        && value
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
        && path
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
}

fn is_git_revision(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|item| item.is_ascii_hexdigit())
}

fn is_sha256(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|item| item.is_ascii_hexdigit())
}

/// Loads canonical JSON and validates every referenced artifact before use.
pub fn validate_manifest_path(path: &Path) -> Result<HybridManifest> {
    let bytes =
        fs::read(path).with_context(|| format!("read hybrid manifest {}", path.display()))?;
    let manifest_value = parse_json_strict(&bytes).context("hybrid manifest is not strict JSON")?;
    let manifest: HybridManifest =
        serde_json::from_value(manifest_value).context("parse hybrid manifest")?;
    ensure!(
        manifest.to_deterministic_json()? == bytes,
        "hybrid manifest is not canonical deterministic JSON"
    );
    manifest.validate_artifacts(path.parent().context("manifest path has no parent")?)?;
    Ok(manifest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ogma_compiler::compile_to_bytecode;
    use ogma_frontend::{ParseRequestOptions, SourceFile, parse};
    use ogma_node_compat::{NODE_PROFILE_VERSION, NODE_REFERENCE_VERSION};
    use oxc_allocator::Allocator;

    #[test]
    fn versioned_native_entry_signature_requires_the_ogm68_v_suffix() {
        assert!(is_versioned_signature(
            "ogma.native-f64:args=2:return=f64:work=16.v1"
        ));
        assert!(is_versioned_signature(
            "ogma.native-f64-poll:args=3:return=f64:max_poll=4.v1"
        ));
        assert!(is_versioned_signature(
            "ogma.native-f64-debug-poll:args=3:return=f64:max_poll=4:entry_poll=0:safepoints=0,3,7.v2"
        ));
        assert!(!is_versioned_signature(
            "ogma.native-f64/v1:args=2:return=f64:work=16"
        ));
        assert!(!is_versioned_signature(
            "ogma.native-f64:args=2:return=f64:work=16.v0"
        ));
    }

    fn portable_artifacts() -> Vec<PortableArtifactInput> {
        let allocator = Allocator::default();
        let source = SourceFile::new(
            "ogm68-test", "memory:///ogm68-test.js", None,
            "function nativeFallback() { return {}; } function dynamicFallback(left, right) { return left + right; }"
        ).unwrap();
        let parsed = parse(&allocator, &source, ParseRequestOptions::default()).unwrap();
        compile_to_bytecode(&parsed)
            .unwrap()
            .functions
            .into_iter()
            .map(|item| {
                let relative_path = format!("portable/{}.ogmb", item.id.replace(':', "_"));
                PortableArtifactInput {
                    id: item.id.clone(),
                    module_id: "ogm68-test-module".to_owned(),
                    function_id: item.id,
                    function_name: item.name,
                    relative_path,
                    bytes: item.artifact.bytes,
                }
            })
            .collect()
    }

    struct TempArtifactDirectory(PathBuf);

    impl TempArtifactDirectory {
        fn create() -> Self {
            let nonce = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "ogma-hybrid-artifacts-{}-{nonce}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempArtifactDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write_artifact_bundle(
        input: &HybridBuildInput,
        manifest: &HybridManifest,
        root: &Path,
    ) -> PathBuf {
        for artifact in &input.portable_artifacts {
            let path = root.join(&artifact.relative_path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, &artifact.bytes).unwrap();
        }
        for object in &input.native_objects {
            let path = root.join(&object.relative_path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, &object.bytes).unwrap();
        }
        let manifest_path = root.join("manifest.ogma-manifest");
        fs::write(&manifest_path, manifest.to_deterministic_json().unwrap()).unwrap();
        manifest_path
    }

    fn enable_native_runtime_features(input: &mut HybridBuildInput) {
        input.runtime_abi.feature_bits = ogma_embedding::FEATURE_NATIVE_ROOT_FRAMES
            | ogma_embedding::FEATURE_NATIVE_EXECUTION_POLLS;
    }

    fn base_input(mode: ProfileMode, backend: Option<BackendCandidate>) -> HybridBuildInput {
        let artifacts = portable_artifacts();
        let functions = artifacts
            .iter()
            .map(|item| FunctionSelectionInput {
                module_id: "ogm68-test-module".to_owned(),
                function_id: item.function_id.clone(),
                function_name: item.function_name.clone(),
                portable_artifact_id: item.id.clone(),
                native_candidate: None,
                native_ineligibility_reasons: Vec::new(),
                profitability: None,
                selection_override: SelectionOverride::Auto,
                source_uri: "memory:///ogm68-test.js".to_owned(),
                source_sha256: "a".repeat(64),
            })
            .collect();
        HybridBuildInput {
            profile_mode: mode,
            module_profile_modes: BTreeMap::new(),
            backend_candidate: backend,
            compiler_revision: "a".repeat(40),
            required_runtime_revision: "b".repeat(40),
            target_triple: target_lexicon::HOST.to_string(),
            runtime_abi: RuntimeAbiRecord {
                major: 1,
                minimum_minor: 3,
                patch: 0,
                feature_bits: 0,
            },
            feature_flags: BTreeSet::new(),
            runtime_component_profile: None,
            module_graph: ModuleGraphInput::default(),
            native_objects: Vec::new(),
            native_module_entries: Vec::new(),
            portable_artifacts: artifacts,
            functions,
        }
    }

    fn native_provider_plan(requirements: BTreeSet<String>) -> NativeProviderBuildPlan {
        use ogma_embedding::{
            CargoProviderTarget, CargoResolvedGraph, CargoResolvedPackage,
            NativeProviderDescriptorV1, NativeProviderRegistry, OgmaAbiVersion,
        };

        let target = target_lexicon::HOST.to_string();
        let package_id = "path+file:///workspace#ogma-test-provider@1.0.0";
        let mut registry = NativeProviderRegistry::default();
        registry
            .register(NativeProviderDescriptorV1::new(
                "ogma.test.native",
                "1.0.0",
                1,
                3,
                7,
                BTreeSet::from([target.clone()]),
                requirements.clone(),
                BTreeSet::new(),
                package_id,
                "ogma_test_provider",
                BTreeSet::new(),
            ))
            .unwrap();
        let host_package_id = "path+file:///workspace#ogma-test-host@1.0.0";
        let cargo = CargoResolvedGraph::new(
            target,
            BTreeSet::from([host_package_id.to_owned()]),
            vec![
                CargoResolvedPackage {
                    id: host_package_id.to_owned(),
                    name: "ogma-test-host".to_owned(),
                    version: "1.0.0".to_owned(),
                    source: None,
                    enabled_features: BTreeSet::new(),
                    targets: vec![CargoProviderTarget {
                        name: "ogma_test_host".to_owned(),
                        crate_types: BTreeSet::from(["lib".to_owned()]),
                    }],
                    dependencies: BTreeSet::from([package_id.to_owned()]),
                },
                CargoResolvedPackage {
                    id: package_id.to_owned(),
                    name: "ogma-test-provider".to_owned(),
                    version: "1.0.0".to_owned(),
                    source: None,
                    enabled_features: BTreeSet::new(),
                    targets: vec![CargoProviderTarget {
                        name: "ogma_test_provider".to_owned(),
                        crate_types: BTreeSet::from(["lib".to_owned()]),
                    }],
                    dependencies: BTreeSet::new(),
                },
            ],
        )
        .unwrap();
        registry
            .resolve(
                &requirements,
                &BTreeMap::new(),
                OgmaAbiVersion::current(),
                &cargo,
            )
            .unwrap()
    }

    fn runtime_component_profile() -> RuntimeComponentProfileRecord {
        RuntimeComponentProfileRecord {
            profile_id: "portable-interpreter-release".to_owned(),
            build_mode: "release".to_owned(),
            execution_backend: "portable-interpreter".to_owned(),
            host_compatibility: "none".to_owned(),
            included_components: BTreeSet::from([
                "ecmascript-semantics".to_owned(),
                "host-abi".to_owned(),
                "host-module-registry".to_owned(),
                "runtime-core".to_owned(),
                "portable-bytecode".to_owned(),
                "bytecode-verifier".to_owned(),
                "portable-interpreter".to_owned(),
            ]),
            stripped_components: BTreeSet::from([
                "native-root-maps".to_owned(),
                "native-aot-execution".to_owned(),
                "node-module-resolver".to_owned(),
                "node-compat-api".to_owned(),
            ]),
            feature_flags: BTreeSet::from([
                "runtime.core".to_owned(),
                "runtime.host-abi".to_owned(),
                "runtime.host-modules".to_owned(),
                "execution.portable-bytecode".to_owned(),
                "execution.bytecode-verifier".to_owned(),
                "execution.interpreter".to_owned(),
            ]),
            report_sha256: sha256_hex(b"ogm28-test-report"),
            repository_revision: Some("c".repeat(40)),
        }
    }

    #[test]
    fn cargo_metadata_adapter_keeps_only_normal_edges_for_provider_linkage() {
        use ogma_embedding::{NativeProviderDescriptorV1, NativeProviderRegistry, OgmaAbiVersion};

        let host = "path+file:///workspace#host-app@1.0.0";
        let provider = "path+file:///workspace#crypto-provider@1.0.0";
        let dev_provider = "path+file:///workspace#dev-only-provider@1.0.0";
        let metadata = format!(
            r#"{{
                "packages": [
                    {{
                        "id": "{host}",
                        "name": "host-app",
                        "version": "1.0.0",
                        "source": null,
                        "targets": [{{"name": "host_app", "crate_types": ["lib"]}}]
                    }},
                    {{
                        "id": "{provider}",
                        "name": "crypto-provider",
                        "version": "1.0.0",
                        "source": null,
                        "targets": [{{"name": "crypto_provider", "crate_types": ["lib"]}}]
                    }},
                    {{
                        "id": "{dev_provider}",
                        "name": "dev-only-provider",
                        "version": "1.0.0",
                        "source": null,
                        "targets": [{{"name": "dev_only_provider", "crate_types": ["lib"]}}]
                    }}
                ],
                "resolve": {{
                    "nodes": [
                        {{
                            "id": "{host}",
                            "features": [],
                            "deps": [
                                {{"pkg": "{provider}", "dep_kinds": [{{"kind": null, "target": null}}]}},
                                {{"pkg": "{dev_provider}", "dep_kinds": [{{"kind": "dev", "target": null}}]}}
                            ]
                        }},
                        {{"id": "{provider}", "features": ["digest"], "deps": []}},
                        {{"id": "{dev_provider}", "features": [], "deps": []}}
                    ]
                }}
            }}"#
        );
        let graph = cargo_resolved_graph_from_metadata_json(
            &metadata,
            target_lexicon::HOST.to_string().as_str(),
            BTreeSet::from([host.to_owned()]),
        )
        .unwrap();
        assert!(
            graph
                .package(provider)
                .unwrap()
                .enabled_features
                .contains("digest")
        );

        let mut registry = NativeProviderRegistry::default();
        registry
            .register(NativeProviderDescriptorV1::new(
                "ogma.crypto.rust",
                "1.0.0",
                1,
                3,
                7,
                BTreeSet::from([target_lexicon::HOST.to_string()]),
                BTreeSet::from(["native.crypto.digest".to_owned()]),
                BTreeSet::new(),
                provider,
                "crypto_provider",
                BTreeSet::from(["digest".to_owned()]),
            ))
            .unwrap();
        let plan = registry
            .resolve(
                &BTreeSet::from(["native.crypto.digest".to_owned()]),
                &BTreeMap::new(),
                OgmaAbiVersion::current(),
                &graph,
            )
            .unwrap();
        assert_eq!(plan.providers().len(), 1);
        assert!(
            plan.providers()[0]
                .required_cargo_features
                .contains("digest")
        );

        let mut dev_only_registry = NativeProviderRegistry::default();
        dev_only_registry
            .register(NativeProviderDescriptorV1::new(
                "ogma.crypto.dev-only",
                "1.0.0",
                1,
                3,
                7,
                BTreeSet::from([target_lexicon::HOST.to_string()]),
                BTreeSet::from(["native.crypto.dev-only".to_owned()]),
                BTreeSet::new(),
                dev_provider,
                "dev_only_provider",
                BTreeSet::new(),
            ))
            .unwrap();
        assert_eq!(
            dev_only_registry
                .resolve(
                    &BTreeSet::from(["native.crypto.dev-only".to_owned()]),
                    &BTreeMap::new(),
                    OgmaAbiVersion::current(),
                    &graph,
                )
                .unwrap_err()
                .code(),
            "cargo_package_not_linked"
        );
    }

    #[test]
    fn runtime_component_profile_snapshot_consumes_only_passing_ogm28_reports() {
        let report = r#"{
            "contractVersion": 1,
            "result": "PASS",
            "repositoryRevision": "cccccccccccccccccccccccccccccccccccccccc",
            "profilePlans": {
                "portable-interpreter-release": {
                    "buildMode": "release",
                    "executionBackend": "portable-interpreter",
                    "hostCompatibility": "none",
                    "includedComponents": ["host-abi", "host-module-registry", "runtime-core"],
                    "strippedComponents": ["native-aot-execution"],
                    "featureFlags": ["runtime.host-abi", "runtime.host-modules", "runtime.core"]
                }
            }
        }"#;
        let profile =
            runtime_component_profile_from_report_json(report, "portable-interpreter-release")
                .unwrap();
        assert_eq!(profile.included_components.len(), 3);
        assert_eq!(
            profile.repository_revision.as_deref(),
            Some("cccccccccccccccccccccccccccccccccccccccc")
        );
        assert_eq!(profile.report_sha256, sha256_hex(report.as_bytes()));
        let failed = report.replace(r#""result": "PASS""#, r#""result": "FAIL""#);
        assert!(
            runtime_component_profile_from_report_json(&failed, "portable-interpreter-release")
                .is_err()
        );
        let duplicate = report.replace(
            r#""result": "PASS","#,
            r#""result": "PASS", "result": "FAIL","#,
        );
        assert!(
            runtime_component_profile_from_report_json(&duplicate, "portable-interpreter-release")
                .is_err(),
            "runtime profile reports must reject duplicate JSON keys",
        );
    }

    #[test]
    fn native_provider_descriptor_contract_is_versioned_and_rejects_unknown_fields() {
        let descriptor = native_provider_descriptor_from_json(include_str!(
            "../../../contracts/native-providers/v1/fixtures/crypto-provider.json"
        ))
        .unwrap();
        assert_eq!(descriptor.provider_id, "ogma.crypto.rust");
        assert_eq!(descriptor.provides.len(), 2);
        assert_eq!(
            descriptor.requires,
            BTreeSet::from(["native.entropy.source".to_owned()])
        );
        assert_eq!(
            descriptor.required_cargo_features,
            BTreeSet::from(["digest".to_owned(), "random".to_owned()])
        );
        let duplicate =
            include_str!("../../../contracts/native-providers/v1/fixtures/crypto-provider.json")
                .replace(
                    r#""descriptorVersion": 1,"#,
                    r#""descriptorVersion": 1, "descriptorVersion": 1,"#,
                );
        assert!(
            native_provider_descriptor_from_json(&duplicate).is_err(),
            "Native Provider descriptors must reject duplicate JSON keys",
        );

        let unknown = native_provider_descriptor_from_json(include_str!(
            "../../../contracts/native-providers/v1/fixtures/unknown-field.json"
        ));
        assert!(unknown.is_err());

        let fixture =
            include_str!("../../../contracts/native-providers/v1/fixtures/crypto-provider.json");
        let duplicate_key = fixture.replace(
            r#""providerId": "ogma.crypto.rust""#,
            r#""providerId": "ogma.crypto.rust",
  "providerId": "ogma.crypto.rust""#,
        );
        assert!(
            native_provider_descriptor_from_json(&duplicate_key).is_err(),
            "descriptor parser must reject duplicate JSON object keys"
        );

        let duplicate = fixture.replace(
            r#""provides": ["native.crypto.digest", "native.crypto.random"]"#,
            r#""provides": ["native.crypto.digest", "native.crypto.digest"]"#,
        );
        assert!(
            native_provider_descriptor_from_json(&duplicate).is_err(),
            "descriptor parser must reject duplicate array values"
        );
    }

    fn executable_object() -> (Vec<u8>, String) {
        let symbol = "ogma_ogm68_test_entry".to_owned();
        let mut object = object::write::Object::new(
            object::BinaryFormat::Elf,
            object::Architecture::X86_64,
            object::Endianness::Little,
        );
        let section = object.add_section(Vec::new(), b".text".to_vec(), object::SectionKind::Text);
        object.append_section_data(section, &[0xc3], 1);
        object.add_symbol(object::write::Symbol {
            name: symbol.as_bytes().to_vec(),
            value: 0,
            size: 1,
            kind: object::SymbolKind::Text,
            scope: object::SymbolScope::Linkage,
            weak: false,
            section: object::write::SymbolSection::Section(section),
            flags: object::SymbolFlags::None,
        });
        object.add_symbol(object::write::Symbol {
            name: b"ogma_ogm68_local_entry".to_vec(),
            value: 0,
            size: 1,
            kind: object::SymbolKind::Text,
            scope: object::SymbolScope::Compilation,
            weak: false,
            section: object::write::SymbolSection::Section(section),
            flags: object::SymbolFlags::None,
        });
        (object.write().unwrap(), symbol)
    }

    #[test]
    fn deterministic_manifest_selects_native_only_with_measured_break_even_and_keeps_fallback() {
        let (bytes, symbol) = executable_object();
        let mut input = base_input(
            ProfileMode::HybridCandidate,
            Some(BackendCandidate::Cranelift),
        );
        enable_native_runtime_features(&mut input);
        input.target_triple = "x86_64-unknown-linux-gnu".to_owned();
        input.native_objects.push(NativeObjectInput {
            id: "native".to_owned(),
            relative_path: "native/test.o".to_owned(),
            bytes,
        });
        let native = input
            .functions
            .iter_mut()
            .find(|item| item.function_name == "nativeFallback")
            .unwrap();
        native.native_candidate = Some(NativeEntryCandidate {
            object_id: "native".to_owned(),
            symbol,
            calling_convention: "C".to_owned(),
            signature: "ogma.native.test.v1".to_owned(),
        });
        native.profitability = Some(ProfitabilityEvidence {
            expected_invocations: 100_000,
            interpreter_ns_per_call: 100,
            native_ns_per_call: 10,
            native_compile_ns: 900_000,
        });
        let first = build_manifest(input.clone()).unwrap();
        let second = build_manifest(input).unwrap();
        assert_eq!(
            first.to_deterministic_json().unwrap(),
            second.to_deterministic_json().unwrap()
        );
        assert!(
            first
                .functions
                .iter()
                .any(|item| matches!(&item.primary_path, PrimaryExecutionPath::NativeAot { .. }))
        );
        assert!(
            first
                .functions
                .iter()
                .any(|item| item.selection_reason == "native.ineligible_or_unsupported")
        );
        assert!(!first.build.production_backend_selected);

        let mut inconsistent_reason = first.clone();
        let native = inconsistent_reason
            .functions
            .iter_mut()
            .find(|item| matches!(&item.primary_path, PrimaryExecutionPath::NativeAot { .. }))
            .unwrap();
        native.selection_reason = "profitability.below_break_even_or_no_saving".to_owned();
        assert!(
            inconsistent_reason.validate_contract().is_err(),
            "manifest validation must reject a selection reason that contradicts measured profitability"
        );
    }

    #[test]
    fn profitability_break_even_and_overrides_are_deterministic() {
        let evidence = ProfitabilityEvidence {
            expected_invocations: 9,
            interpreter_ns_per_call: 100,
            native_ns_per_call: 0,
            native_compile_ns: 901,
        };
        assert_eq!(evidence.break_even_invocations(), Some(10));
        assert!(!evidence.is_profitable());
        assert!(
            ProfitabilityEvidence {
                expected_invocations: 10,
                ..evidence
            }
            .is_profitable()
        );
        assert_eq!(
            ProfitabilityEvidence {
                interpreter_ns_per_call: 10,
                native_ns_per_call: 10,
                ..evidence
            }
            .break_even_invocations(),
            None
        );

        let exact_parity = ProfitabilityEvidence {
            expected_invocations: 10,
            interpreter_ns_per_call: 100,
            native_ns_per_call: 10,
            native_compile_ns: 900,
        };
        assert_eq!(exact_parity.break_even_invocations(), Some(11));
        assert!(!exact_parity.is_profitable());
        assert!(
            ProfitabilityEvidence {
                expected_invocations: 11,
                ..exact_parity
            }
            .is_profitable(),
            "native selection requires positive net savings, not exact lifetime cost parity"
        );

        let (bytes, symbol) = executable_object();
        let mut input = base_input(ProfileMode::HybridCandidate, Some(BackendCandidate::Llvm));
        enable_native_runtime_features(&mut input);
        input.target_triple = "x86_64-unknown-linux-gnu".to_owned();
        input.native_objects.push(NativeObjectInput {
            id: "candidate".to_owned(),
            relative_path: "native/candidate.o".to_owned(),
            bytes,
        });
        let function = input
            .functions
            .iter_mut()
            .find(|item| item.function_name == "nativeFallback")
            .unwrap();
        function.native_candidate = Some(NativeEntryCandidate {
            object_id: "candidate".to_owned(),
            symbol,
            calling_convention: "C".to_owned(),
            signature: "test.v1".to_owned(),
        });
        function.selection_override = SelectionOverride::ForceNativeCandidate;
        let manifest = build_manifest(input).unwrap();
        let selected = manifest
            .functions
            .iter()
            .find(|item| item.function_name == "nativeFallback")
            .unwrap();
        assert_eq!(
            selected.selection_reason,
            "override.force_native_candidate_diagnostic_only"
        );
    }

    #[test]
    fn interpreter_only_profile_has_no_native_dependencies() {
        let manifest = build_manifest(base_input(ProfileMode::InterpreterOnly, None)).unwrap();
        assert!(manifest.native_objects.is_empty());
        assert!(manifest.backend_candidate.is_none());
        assert_eq!(manifest.target.triple, "portable");
        assert_eq!(manifest.target.support_status, "portable");
        assert!(manifest.functions.iter().all(|item| matches!(
            &item.primary_path,
            PrimaryExecutionPath::PortableInterpreter { .. }
        )));

        let mut invalid_target = manifest;
        invalid_target.target.support_status = "host-proof-only".to_owned();
        assert!(invalid_target.validate_contract().is_err());
    }

    #[test]
    fn module_profile_override_forces_portable_path_over_function_native_override() {
        let (bytes, symbol) = executable_object();
        let mut input = base_input(
            ProfileMode::HybridCandidate,
            Some(BackendCandidate::Cranelift),
        );
        enable_native_runtime_features(&mut input);
        input.target_triple = "x86_64-unknown-linux-gnu".to_owned();
        input.native_objects.push(NativeObjectInput {
            id: "candidate".to_owned(),
            relative_path: "native/candidate.o".to_owned(),
            bytes,
        });
        let native = input
            .functions
            .iter_mut()
            .find(|item| item.function_name == "nativeFallback")
            .unwrap();
        native.module_id = "native-module".to_owned();
        input
            .portable_artifacts
            .iter_mut()
            .find(|artifact| artifact.id == native.portable_artifact_id)
            .unwrap()
            .module_id = "native-module".to_owned();
        native.native_candidate = Some(NativeEntryCandidate {
            object_id: "candidate".to_owned(),
            symbol: symbol.clone(),
            calling_convention: "C".to_owned(),
            signature: "test.v1".to_owned(),
        });
        native.selection_override = SelectionOverride::ForceNativeCandidate;

        let portable = input
            .functions
            .iter_mut()
            .find(|item| item.function_name == "dynamicFallback")
            .unwrap();
        portable.module_id = "portable-module".to_owned();
        input
            .portable_artifacts
            .iter_mut()
            .find(|artifact| artifact.id == portable.portable_artifact_id)
            .unwrap()
            .module_id = "portable-module".to_owned();
        portable.native_candidate = Some(NativeEntryCandidate {
            object_id: "candidate".to_owned(),
            symbol,
            calling_convention: "C".to_owned(),
            signature: "test.v1".to_owned(),
        });
        portable.selection_override = SelectionOverride::ForceNativeCandidate;
        input
            .module_profile_modes
            .insert("portable-module".to_owned(), ProfileMode::InterpreterOnly);

        let manifest = build_manifest(input).unwrap();
        let native = manifest
            .functions
            .iter()
            .find(|item| item.function_name == "nativeFallback")
            .unwrap();
        assert!(matches!(
            &native.primary_path,
            PrimaryExecutionPath::NativeAot { .. }
        ));
        let portable = manifest
            .functions
            .iter()
            .find(|item| item.function_name == "dynamicFallback")
            .unwrap();
        assert!(matches!(
            &portable.primary_path,
            PrimaryExecutionPath::PortableInterpreter { .. }
        ));
        assert_eq!(portable.selection_reason, "profile.interpreter_only");
        let portable_module = manifest
            .modules
            .iter()
            .find(|item| item.module_id == "portable-module")
            .unwrap();
        assert_eq!(portable_module.profile_mode, ProfileMode::InterpreterOnly);
        assert!(portable_module.native_function_ids.is_empty());
        assert_eq!(
            portable_module.portable_function_ids,
            vec![portable.function_id.clone()]
        );
    }

    #[test]
    fn function_ids_are_module_local_and_artifact_ids_are_globally_scoped() {
        let mut input = base_input(ProfileMode::HybridCandidate, None);
        let first = input.functions[0].clone();
        let original_artifact = input
            .portable_artifacts
            .iter()
            .find(|item| item.id == first.portable_artifact_id)
            .unwrap()
            .clone();

        let second_module = "second-module".to_owned();
        let second_artifact_id = format!("ogmb:{second_module}:{}", first.function_id);
        let mut second_artifact = original_artifact.clone();
        second_artifact.id = second_artifact_id.clone();
        second_artifact.module_id = second_module.clone();
        second_artifact.relative_path = format!("portable/{second_module}/same-local-id.ogmb");
        input.portable_artifacts.push(second_artifact);

        let mut second_function = first.clone();
        second_function.module_id = second_module.clone();
        second_function.portable_artifact_id = second_artifact_id;
        second_function.native_candidate = None;
        second_function.native_ineligibility_reasons.clear();
        second_function.selection_override = SelectionOverride::Auto;
        input.functions.push(second_function);

        let manifest = build_manifest(input).unwrap();
        let same_ids = manifest
            .functions
            .iter()
            .filter(|item| item.function_id == first.function_id)
            .collect::<Vec<_>>();
        assert_eq!(same_ids.len(), 2);
        assert_ne!(same_ids[0].module_id, same_ids[1].module_id);
        assert_ne!(
            same_ids[0].portable_fallback_artifact_id,
            same_ids[1].portable_fallback_artifact_id
        );
    }

    #[test]
    fn unsupported_dynamic_operation_reason_is_preserved_in_manifest() {
        let mut input = base_input(ProfileMode::HybridCandidate, None);
        let dynamic = input
            .functions
            .iter_mut()
            .find(|item| item.function_name == "dynamicFallback")
            .unwrap();
        dynamic.native_ineligibility_reasons = vec!["native.dynamic_add_fallback".to_owned()];
        let manifest = build_manifest(input).unwrap();
        let dynamic = manifest
            .functions
            .iter()
            .find(|item| item.function_name == "dynamicFallback")
            .unwrap();
        assert_eq!(
            dynamic.selection_reason,
            "native.ineligible.native.dynamic_add_fallback"
        );
        assert_eq!(
            dynamic.native_ineligibility_reasons,
            vec!["native.dynamic_add_fallback".to_owned()]
        );
    }

    #[test]
    fn native_selection_requires_object_and_exported_symbol() {
        let (bytes, _) = executable_object();
        let mut input = base_input(
            ProfileMode::HybridCandidate,
            Some(BackendCandidate::Cranelift),
        );
        enable_native_runtime_features(&mut input);
        input.target_triple = "x86_64-unknown-linux-gnu".to_owned();
        input.native_objects.push(NativeObjectInput {
            id: "present".to_owned(),
            relative_path: "native/test.o".to_owned(),
            bytes,
        });
        input.functions[0].native_candidate = Some(NativeEntryCandidate {
            object_id: "present".to_owned(),
            symbol: "not_exported".to_owned(),
            calling_convention: "C".to_owned(),
            signature: "x.v1".to_owned(),
        });
        input.functions[0].selection_override = SelectionOverride::ForceNativeCandidate;
        assert!(build_manifest(input.clone()).is_err());

        input.functions[0].native_candidate.as_mut().unwrap().symbol =
            "ogma_ogm68_local_entry".to_owned();
        let error = build_manifest(input).unwrap_err().to_string();
        assert!(error.contains("not exported from object"));
    }

    #[test]
    fn force_native_override_cannot_bypass_lowering_ineligibility() {
        let (bytes, symbol) = executable_object();
        let mut input = base_input(
            ProfileMode::HybridCandidate,
            Some(BackendCandidate::Cranelift),
        );
        enable_native_runtime_features(&mut input);
        input.target_triple = "x86_64-unknown-linux-gnu".to_owned();
        input.native_objects.push(NativeObjectInput {
            id: "candidate".to_owned(),
            relative_path: "native/candidate.o".to_owned(),
            bytes,
        });
        let function = input
            .functions
            .iter_mut()
            .find(|item| item.function_name == "nativeFallback")
            .unwrap();
        function.native_candidate = Some(NativeEntryCandidate {
            object_id: "candidate".to_owned(),
            symbol,
            calling_convention: "C".to_owned(),
            signature: "test.v1".to_owned(),
        });
        function.native_ineligibility_reasons = vec!["native.dynamic_add_fallback".to_owned()];
        function.selection_override = SelectionOverride::ForceNativeCandidate;

        let error = build_manifest(input).unwrap_err().to_string();
        assert!(error.contains("native candidate and native ineligibility reasons"));
    }

    #[test]
    fn module_reference_edges_merge_imports_and_serialize_deterministically() {
        let mut first = base_input(ProfileMode::HybridCandidate, None);
        let dependency = HostModuleDefinition::host(
            "ogma:reference-target",
            "1.0.0",
            BTreeSet::new(),
            BTreeSet::from(["alpha".to_owned(), "beta".to_owned()]),
            BTreeSet::new(),
            BTreeSet::new(),
            BTreeSet::new(),
        );
        first
            .module_graph
            .roots
            .insert(dependency.specifier.clone());
        first.module_graph.modules.push(dependency);
        first.module_graph.runtime_imports = vec![
            ModuleReference {
                from: APPLICATION_MODULE_SENTINEL.to_owned(),
                specifier: "ogma:reference-target".to_owned(),
                imported_names: BTreeSet::from(["beta".to_owned()]),
            },
            ModuleReference {
                from: APPLICATION_MODULE_SENTINEL.to_owned(),
                specifier: "ogma:reference-target".to_owned(),
                imported_names: BTreeSet::from(["alpha".to_owned()]),
            },
        ];
        let mut second = first.clone();
        second.module_graph.runtime_imports.reverse();

        let first_manifest = build_manifest(first).unwrap();
        let second_manifest = build_manifest(second).unwrap();
        assert_eq!(
            first_manifest.to_deterministic_json().unwrap(),
            second_manifest.to_deterministic_json().unwrap()
        );
        assert_eq!(first_manifest.module_graph.runtime_imports.len(), 1);
        assert_eq!(
            first_manifest.module_graph.runtime_imports[0].imported_names,
            BTreeSet::from(["alpha".to_owned(), "beta".to_owned()])
        );
    }

    #[test]
    fn module_graph_closes_transitive_imports_and_strips_unreferenced_modules() {
        let mut input = base_input(ProfileMode::HybridCandidate, None);
        let leaf = HostModuleDefinition::host(
            "ogma:leaf",
            "1.0.0",
            BTreeSet::new(),
            ["read".to_owned()].into_iter().collect(),
            ["storage.v1".to_owned()].into_iter().collect(),
            ["storage.read".to_owned()].into_iter().collect(),
            ["native.storage.read".to_owned()].into_iter().collect(),
        );
        let root = HostModuleDefinition::host(
            "ogma:root",
            "1.0.0",
            ["ogma:leaf".to_owned()].into_iter().collect(),
            BTreeSet::new(),
            BTreeSet::new(),
            BTreeSet::new(),
            ["native.storage.read".to_owned()].into_iter().collect(),
        );
        let unused = HostModuleDefinition::host(
            "ogma:unused",
            "1.0.0",
            BTreeSet::new(),
            BTreeSet::new(),
            BTreeSet::new(),
            BTreeSet::new(),
            BTreeSet::from(["native.unused.storage".to_owned()]),
        );
        input.module_graph.modules = vec![root, leaf, unused];
        input.module_graph.runtime_imports.push(ModuleReference {
            from: APPLICATION_MODULE_SENTINEL.to_owned(),
            specifier: "ogma:root".to_owned(),
            imported_names: BTreeSet::new(),
        });
        input
            .module_graph
            .enabled_features
            .insert("storage.v1".to_owned());
        input.feature_flags.insert("storage.v1".to_owned());
        input
            .module_graph
            .granted_capabilities
            .insert("storage.read".to_owned());
        input.module_graph.enabled_native_requirements = BTreeSet::from([
            "native.storage.read".to_owned(),
            "native.unused.storage".to_owned(),
        ]);
        input.module_graph.native_provider_plan = Some(native_provider_plan(BTreeSet::from([
            "native.storage.read".to_owned(),
        ])));
        let runtime_profile = runtime_component_profile();
        input
            .feature_flags
            .extend(runtime_profile.feature_flags.iter().cloned());
        input.runtime_component_profile = Some(runtime_profile);
        let manifest = build_manifest(input.clone()).unwrap();
        let repeated = build_manifest(input).unwrap();
        assert_eq!(
            manifest, repeated,
            "provider closure and serialized manifest must be deterministic"
        );
        assert_eq!(
            manifest
                .module_graph
                .included_modules
                .iter()
                .map(|item| item.specifier.as_str())
                .collect::<Vec<_>>(),
            vec!["ogma:leaf", "ogma:root"]
        );
        assert_eq!(manifest.module_graph.stripped_modules, vec!["ogma:unused"]);
        let provider_plan = manifest
            .module_graph
            .native_provider_plan
            .as_ref()
            .expect("native provider closure");
        assert_eq!(provider_plan.providers.len(), 1);
        assert_eq!(provider_plan.requirement_mappings.len(), 1);
        assert_eq!(provider_plan.providers[0].provider_id, "ogma.test.native");
        assert_eq!(provider_plan.native_artifacts.len(), 1);
        assert_eq!(
            provider_plan.providers[0].required_cargo_features,
            BTreeSet::new()
        );
        assert!(
            manifest
                .module_graph
                .enabled_native_requirements
                .contains("native.unused.storage")
        );
        assert!(
            provider_plan
                .requirement_mappings
                .iter()
                .all(|mapping| mapping.requirement_id != "native.unused.storage"),
            "allow-listed requirements of stripped modules must not select providers"
        );
        let runtime_profile = manifest
            .runtime_component_profile
            .as_ref()
            .expect("validated runtime component profile");
        assert!(
            runtime_profile
                .included_components
                .contains("host-module-registry")
        );
        assert_eq!(runtime_profile.report_sha256.len(), 64);
        assert_eq!(
            provider_plan.root_requirements,
            BTreeSet::from(["native.storage.read".to_owned()])
        );
        assert!(
            manifest.native_objects.is_empty(),
            "regression fixture must exercise provider plans before native objects are emitted"
        );
        assert_eq!(manifest.target.triple, target_lexicon::HOST.to_string());
        assert_eq!(manifest.target.support_status, "provider-only");
        assert_eq!(manifest.target.architecture, "not_emitted");
        let mut mismatched_provider_target = manifest.clone();
        let mismatched_plan = mismatched_provider_target
            .module_graph
            .native_provider_plan
            .as_mut()
            .unwrap();
        mismatched_plan.target_triple = "aarch64-unknown-linux-gnu".to_owned();
        mismatched_plan.providers[0]
            .supported_targets
            .insert("aarch64-unknown-linux-gnu".to_owned());
        assert!(
            mismatched_provider_target.validate_contract().is_err(),
            "provider Cargo target must match the application target even before native objects exist"
        );

        let mut invalid_provider_plan = manifest.clone();
        invalid_provider_plan
            .module_graph
            .native_provider_plan
            .as_mut()
            .unwrap()
            .requirement_mappings[0]
            .provider_id = "ogma.missing.provider".to_owned();
        assert!(
            invalid_provider_plan.validate_contract().is_err(),
            "provider mappings cannot reference absent provider implementations"
        );

        let mut unrelated_requirement = manifest.clone();
        let unrelated_plan = unrelated_requirement
            .module_graph
            .native_provider_plan
            .as_mut()
            .unwrap();
        unrelated_plan.providers[0]
            .provides
            .insert("native.unrequested.service".to_owned());
        unrelated_plan.requirement_mappings.insert(
            0,
            NativeRequirementProviderRecord {
                requirement_id: "native.unrequested.service".to_owned(),
                provider_id: "ogma.test.native".to_owned(),
            },
        );
        assert!(
            unrelated_requirement.validate_contract().is_err(),
            "manifest cannot add an unrelated but otherwise valid provider mapping"
        );

        let mut transitive_provider_plan = manifest.clone();
        let transitive_plan = transitive_provider_plan
            .module_graph
            .native_provider_plan
            .as_mut()
            .unwrap();
        let mut root_provider = transitive_plan.providers[0].clone();
        root_provider
            .requires
            .insert("native.storage.key".to_owned());
        transitive_plan.providers[0] = root_provider.clone();
        let mut transitive_provider = root_provider.clone();
        transitive_provider.provider_id = "ogma.test.key".to_owned();
        transitive_provider.provides = BTreeSet::from(["native.storage.key".to_owned()]);
        transitive_provider.requires.clear();
        transitive_provider.cargo_package_id =
            "path+file:///workspace#ogma-test-key-provider@1.0.0".to_owned();
        transitive_provider.cargo_package_name = "ogma-test-key-provider".to_owned();
        transitive_provider.cargo_package_version = "1.0.0".to_owned();
        transitive_provider.cargo_target_name = "ogma_test_key_provider".to_owned();
        transitive_plan.providers.push(transitive_provider);
        transitive_plan
            .providers
            .sort_by(|left, right| left.provider_id.cmp(&right.provider_id));
        transitive_plan.requirement_mappings.insert(
            0,
            NativeRequirementProviderRecord {
                requirement_id: "native.storage.key".to_owned(),
                provider_id: "ogma.test.key".to_owned(),
            },
        );
        let mut transitive_artifact = transitive_plan.native_artifacts[0].clone();
        transitive_artifact.provider_id = "ogma.test.key".to_owned();
        transitive_artifact.cargo_package_id =
            "path+file:///workspace#ogma-test-key-provider@1.0.0".to_owned();
        transitive_artifact.cargo_target_name = "ogma_test_key_provider".to_owned();
        transitive_plan.native_artifacts.push(transitive_artifact);
        transitive_plan
            .native_artifacts
            .sort_by(|left, right| left.provider_id.cmp(&right.provider_id));
        assert!(
            transitive_provider_plan.validate_contract().is_ok(),
            "manifest must preserve the complete deterministic transitive provider closure"
        );

        let mut duplicate_artifact_plan = transitive_provider_plan.clone();
        let duplicate_plan = duplicate_artifact_plan
            .module_graph
            .native_provider_plan
            .as_mut()
            .unwrap();
        let source_provider = duplicate_plan
            .providers
            .iter()
            .find(|provider| provider.provider_id == "ogma.test.key")
            .unwrap()
            .clone();
        let duplicate_provider = duplicate_plan
            .providers
            .iter_mut()
            .find(|provider| provider.provider_id == "ogma.test.native")
            .unwrap();
        duplicate_provider.cargo_package_id = source_provider.cargo_package_id.clone();
        duplicate_provider.cargo_package_name = source_provider.cargo_package_name.clone();
        duplicate_provider.cargo_package_version = source_provider.cargo_package_version.clone();
        duplicate_provider.cargo_source = source_provider.cargo_source.clone();
        duplicate_provider.cargo_enabled_features = source_provider.cargo_enabled_features.clone();
        duplicate_provider.cargo_target_name = source_provider.cargo_target_name.clone();
        let duplicate_artifact = duplicate_plan
            .native_artifacts
            .iter_mut()
            .find(|artifact| artifact.provider_id == "ogma.test.native")
            .unwrap();
        duplicate_artifact.cargo_package_id = source_provider.cargo_package_id.clone();
        duplicate_artifact.cargo_target_name = source_provider.cargo_target_name.clone();
        assert!(
            duplicate_artifact_plan.validate_contract().is_err(),
            "manifest cannot assign the same Cargo library target to distinct providers"
        );

        let mut cyclic_provider_plan = manifest.clone();
        let cyclic_plan = cyclic_provider_plan
            .module_graph
            .native_provider_plan
            .as_mut()
            .unwrap();
        let mut root_provider = cyclic_plan.providers[0].clone();
        root_provider
            .requires
            .insert("native.storage.child".to_owned());
        let mut child_provider = root_provider.clone();
        child_provider.provider_id = "ogma.test.child".to_owned();
        child_provider.provides = BTreeSet::from(["native.storage.child".to_owned()]);
        child_provider.requires = BTreeSet::from(["native.storage.read".to_owned()]);
        child_provider.cargo_package_id =
            "path+file:///workspace#ogma-child-provider@1.0.0".to_owned();
        child_provider.cargo_package_name = "ogma-child-provider".to_owned();
        child_provider.cargo_package_version = "1.0.0".to_owned();
        child_provider.cargo_target_name = "ogma_child_provider".to_owned();
        cyclic_plan.providers[0] = child_provider;
        cyclic_plan.providers.push(root_provider);
        let mut child_artifact = cyclic_plan.native_artifacts[0].clone();
        child_artifact.provider_id = "ogma.test.child".to_owned();
        child_artifact.cargo_package_id =
            "path+file:///workspace#ogma-child-provider@1.0.0".to_owned();
        child_artifact.cargo_target_name = "ogma_child_provider".to_owned();
        cyclic_plan.native_artifacts.insert(0, child_artifact);
        cyclic_plan.requirement_mappings.insert(
            0,
            NativeRequirementProviderRecord {
                requirement_id: "native.storage.child".to_owned(),
                provider_id: "ogma.test.child".to_owned(),
            },
        );
        assert!(
            cyclic_provider_plan.validate_contract().is_err(),
            "manifest cannot contain a cyclic Native Provider dependency closure"
        );
        assert_eq!(
            manifest.module_graph.roots,
            BTreeSet::from(["ogma:root".to_owned()])
        );
        let mut unreachable = manifest.clone();
        unreachable
            .module_graph
            .included_modules
            .push(HostModuleDefinition::host(
                "ogma:z-unreachable",
                "1.0.0",
                BTreeSet::new(),
                BTreeSet::new(),
                BTreeSet::new(),
                BTreeSet::new(),
                BTreeSet::new(),
            ));
        assert!(
            unreachable.validate_contract().is_err(),
            "manifest must not retain modules outside the application root closure"
        );
    }

    #[test]
    fn module_graph_roots_retain_application_imports_even_when_transitively_reachable() {
        let mut input = base_input(ProfileMode::HybridCandidate, None);
        let dependency = HostModuleDefinition::host(
            "ogma:application-dependency",
            "1.0.0",
            BTreeSet::new(),
            BTreeSet::new(),
            BTreeSet::new(),
            BTreeSet::new(),
            BTreeSet::new(),
        );
        let root = HostModuleDefinition::host(
            "ogma:application-root",
            "1.0.0",
            BTreeSet::from([dependency.specifier.clone()]),
            BTreeSet::new(),
            BTreeSet::new(),
            BTreeSet::new(),
            BTreeSet::new(),
        );
        input.module_graph.roots.insert(root.specifier.clone());
        input.module_graph.modules.extend([root, dependency]);
        for specifier in ["ogma:application-root", "ogma:application-dependency"] {
            input.module_graph.runtime_imports.push(ModuleReference {
                from: APPLICATION_MODULE_SENTINEL.to_owned(),
                specifier: specifier.to_owned(),
                imported_names: BTreeSet::new(),
            });
        }
        let mut manifest = build_manifest(input).unwrap();
        manifest
            .module_graph
            .roots
            .remove("ogma:application-dependency");
        assert!(
            manifest.validate_contract().is_err(),
            "application-level imports must remain explicit roots even when reachable through another root"
        );
    }

    #[test]
    fn module_graph_walk_is_stack_safe_for_deep_dependency_chains() {
        let mut input = base_input(ProfileMode::HybridCandidate, None);
        let count = 4096usize;
        let mut modules = Vec::with_capacity(count);
        for index in 0..count {
            let specifier = format!("ogma:deep-{index:04}");
            let dependencies = if index + 1 < count {
                BTreeSet::from([format!("ogma:deep-{:04}", index + 1)])
            } else {
                BTreeSet::new()
            };
            modules.push(HostModuleDefinition::host(
                specifier,
                "1.0.0",
                dependencies,
                BTreeSet::new(),
                BTreeSet::new(),
                BTreeSet::new(),
                BTreeSet::new(),
            ));
        }
        input.module_graph.roots.insert("ogma:deep-0000".to_owned());
        input.module_graph.modules = modules;
        let manifest = build_manifest(input).unwrap();
        assert_eq!(manifest.module_graph.included_modules.len(), count);
        assert_eq!(manifest.module_graph.roots.len(), 1);
    }

    #[test]
    fn native_module_entries_are_bound_to_retained_exports_imports_and_object_symbols() {
        let (bytes, symbol) = executable_object();
        let mut input = base_input(
            ProfileMode::HybridCandidate,
            Some(BackendCandidate::Cranelift),
        );
        enable_native_runtime_features(&mut input);
        input.target_triple = "x86_64-unknown-linux-gnu".to_owned();
        input.native_objects.push(NativeObjectInput {
            id: "transition".to_owned(),
            relative_path: "native/transition.o".to_owned(),
            bytes,
        });
        let module = HostModuleDefinition::host(
            "ogma:runtime.native-transition",
            "1.0.0",
            BTreeSet::new(),
            BTreeSet::from(["call".to_owned()]),
            BTreeSet::new(),
            BTreeSet::new(),
            BTreeSet::new(),
        );
        input.module_graph.roots.insert(module.specifier.clone());
        input.module_graph.modules.push(module);
        input
            .module_graph
            .native_module_references
            .push(ModuleReference {
                from: APPLICATION_MODULE_SENTINEL.to_owned(),
                specifier: "ogma:runtime.native-transition".to_owned(),
                imported_names: BTreeSet::from(["call".to_owned()]),
            });
        input.native_module_entries.push(NativeModuleEntryRecord {
            module_id: "ogma:runtime.native-transition".to_owned(),
            object_id: "transition".to_owned(),
            export_name: "call".to_owned(),
            symbol,
            calling_convention: "C".to_owned(),
            signature: "ogma.native.transition.v1".to_owned(),
        });
        let manifest = build_manifest(input.clone()).unwrap();
        assert_eq!(manifest.native_module_entries.len(), 1);
        assert_eq!(manifest.native_module_entries[0].export_name, "call");

        let mut missing_export = input.clone();
        missing_export.module_graph.modules[0].exports.clear();
        assert!(build_manifest(missing_export).is_err());
        let mut missing_import = input.clone();
        missing_import.module_graph.native_module_references.clear();
        assert!(build_manifest(missing_import).is_err());
        let mut missing_symbol = input;
        missing_symbol.native_module_entries[0].symbol = "not-exported".to_owned();
        assert!(build_manifest(missing_symbol).is_err());
    }

    #[test]
    fn native_artifact_manifest_requires_shadow_root_and_execution_poll_abi_features() {
        let (bytes, _) = executable_object();
        let mut input = base_input(
            ProfileMode::HybridCandidate,
            Some(BackendCandidate::Cranelift),
        );
        input.target_triple = "x86_64-unknown-linux-gnu".to_owned();
        input.native_objects.push(NativeObjectInput {
            id: "native".to_owned(),
            relative_path: "native/test.o".to_owned(),
            bytes,
        });
        let error = build_manifest(input).unwrap_err().to_string();
        assert!(error.contains("omits required Runtime ABI features"));
    }

    #[test]
    fn native_objects_are_restricted_to_the_initial_supported_target() {
        let (bytes, _) = executable_object();
        let mut input = base_input(
            ProfileMode::HybridCandidate,
            Some(BackendCandidate::Cranelift),
        );
        enable_native_runtime_features(&mut input);
        input.native_objects.push(NativeObjectInput {
            id: "native".to_owned(),
            relative_path: "native/test.o".to_owned(),
            bytes,
        });
        input.target_triple = "x86_64-pc-windows-msvc".to_owned();
        assert!(
            build_manifest(input)
                .unwrap_err()
                .to_string()
                .contains("limited to x86_64-unknown-linux-gnu")
        );
    }

    #[test]
    fn missing_modules_capabilities_features_and_native_services_fail_closed() {
        let mut input = base_input(ProfileMode::HybridCandidate, None);
        input.module_graph.modules.push(HostModuleDefinition::host(
            "ogma:secure",
            "1.0.0",
            BTreeSet::new(),
            BTreeSet::new(),
            ["secure.v1".to_owned()].into_iter().collect(),
            ["secure.read".to_owned()].into_iter().collect(),
            ["native.secure.read".to_owned()].into_iter().collect(),
        ));
        input.module_graph.roots.insert("ogma:secure".to_owned());
        assert!(
            build_manifest(input.clone())
                .unwrap_err()
                .to_string()
                .contains("features")
        );
        input
            .module_graph
            .enabled_features
            .insert("secure.v1".to_owned());
        assert!(
            build_manifest(input.clone())
                .unwrap_err()
                .to_string()
                .contains("capabilities")
        );
        input
            .module_graph
            .granted_capabilities
            .insert("secure.read".to_owned());
        assert!(
            build_manifest(input.clone())
                .unwrap_err()
                .to_string()
                .contains("logical Native requirements are not enabled")
        );
        input.feature_flags.insert("secure.v1".to_owned());
        input.module_graph.enabled_native_requirements =
            BTreeSet::from(["native.secure.read".to_owned()]);
        let runtime_profile = runtime_component_profile();
        input
            .feature_flags
            .extend(runtime_profile.feature_flags.iter().cloned());
        input.runtime_component_profile = Some(runtime_profile);
        assert!(
            build_manifest(input.clone())
                .unwrap_err()
                .to_string()
                .contains("required native services need a resolved Native Provider plan")
        );
        input.module_graph.native_provider_plan = Some(native_provider_plan(BTreeSet::from([
            "native.secure.read".to_owned(),
        ])));
        let mut missing_runtime_profile = input.clone();
        missing_runtime_profile.runtime_component_profile = None;
        assert!(
            build_manifest(missing_runtime_profile)
                .unwrap_err()
                .to_string()
                .contains("requires a validated OGM-28 runtime-component profile snapshot")
        );
        let mut stripped_host_module = input.clone();
        stripped_host_module
            .runtime_component_profile
            .as_mut()
            .unwrap()
            .included_components
            .remove("host-module-registry");
        assert!(
            build_manifest(stripped_host_module)
                .unwrap_err()
                .to_string()
                .contains("requires host-abi and host-module-registry")
        );
        let mut wrong_target = input.clone();
        wrong_target.target_triple = "aarch64-unknown-linux-gnu".to_owned();
        assert!(
            build_manifest(wrong_target)
                .unwrap_err()
                .to_string()
                .contains("does not match application target")
        );
        let mut wrong_abi = input.clone();
        // Runtime ABI 1.7 is current; a manifest requiring 1.8 must remain
        // fail-closed even when all providers advertise support through 1.7.
        wrong_abi.runtime_abi.minimum_minor = 8;
        assert!(
            build_manifest(wrong_abi)
                .unwrap_err()
                .to_string()
                .contains("does not satisfy application Runtime ABI")
        );
        input.module_graph.roots.insert("ogma:missing".to_owned());
        assert!(build_manifest(input).is_err());
    }

    #[test]
    fn node_profile_uses_canonical_registry_and_rejects_deferred_compatibility() {
        let registry = BuiltinRegistry::initial();
        let module =
            node_module_definition(&registry, "module", &["isBuiltin".to_owned()]).unwrap();
        assert_eq!(module.specifier, "node:module");
        assert_eq!(
            module.node_profile.as_ref().unwrap().profile_version,
            NODE_PROFILE_VERSION
        );
        assert_eq!(
            module.node_profile.as_ref().unwrap().node_reference_version,
            NODE_REFERENCE_VERSION
        );
        assert!(
            node_module_definition(&registry, "node:crypto", &["createHash".to_owned()]).is_err()
        );
    }

    #[test]
    fn manifest_rejects_node_exports_that_do_not_match_the_canonical_registry() {
        let mut input = base_input(ProfileMode::HybridCandidate, None);
        let module = initial_node_module_definition("module", &["isBuiltin".to_owned()]).unwrap();
        input.module_graph.roots.insert(module.specifier.clone());
        input.module_graph.modules.push(module);
        let mut manifest = build_manifest(input).unwrap();
        let node = manifest
            .module_graph
            .included_modules
            .iter_mut()
            .find(|item| item.specifier == "node:module")
            .unwrap();
        let export = &mut node.node_profile.as_mut().unwrap().selected_exports[0];
        export.owner = "node_host".to_owned();
        assert!(
            manifest.validate_contract().is_err(),
            "manifest loader must not trust forged Node builtin ownership metadata"
        );
    }

    #[test]
    fn manifest_validation_rejects_cycles_and_undeclared_module_edges() {
        let mut input = base_input(ProfileMode::HybridCandidate, None);
        let target = HostModuleDefinition::host(
            "ogma:dependency",
            "1.0.0",
            BTreeSet::new(),
            BTreeSet::new(),
            BTreeSet::new(),
            BTreeSet::new(),
            BTreeSet::new(),
        );
        let source = HostModuleDefinition::host(
            "ogma:source",
            "1.0.0",
            BTreeSet::from([target.specifier.clone()]),
            BTreeSet::new(),
            BTreeSet::new(),
            BTreeSet::new(),
            BTreeSet::new(),
        );
        input.module_graph.roots.insert(source.specifier.clone());
        input.module_graph.roots.insert(target.specifier.clone());
        input.module_graph.modules.extend([source, target]);
        input.module_graph.runtime_imports.push(ModuleReference {
            from: "ogma:source".to_owned(),
            specifier: "ogma:dependency".to_owned(),
            imported_names: BTreeSet::new(),
        });
        let mut manifest = build_manifest(input).unwrap();
        manifest
            .module_graph
            .included_modules
            .iter_mut()
            .find(|item| item.specifier == "ogma:dependency")
            .unwrap()
            .dependencies
            .insert("ogma:source".to_owned());
        assert!(
            manifest.validate_contract().is_err(),
            "manifest loader must reject cyclic module dependency graphs"
        );

        let undeclared = build_manifest({
            let mut input = base_input(ProfileMode::HybridCandidate, None);
            let target = HostModuleDefinition::host(
                "ogma:dependency",
                "1.0.0",
                BTreeSet::new(),
                BTreeSet::new(),
                BTreeSet::new(),
                BTreeSet::new(),
                BTreeSet::new(),
            );
            let source = HostModuleDefinition::host(
                "ogma:source",
                "1.0.0",
                BTreeSet::new(),
                BTreeSet::new(),
                BTreeSet::new(),
                BTreeSet::new(),
                BTreeSet::new(),
            );
            input.module_graph.roots.insert(source.specifier.clone());
            input.module_graph.modules.extend([source, target]);
            input.module_graph.runtime_imports.push(ModuleReference {
                from: "ogma:source".to_owned(),
                specifier: "ogma:dependency".to_owned(),
                imported_names: BTreeSet::new(),
            });
            input
        });
        assert!(
            undeclared.is_err(),
            "manifest producer must reject a runtime import omitted from its source module dependency list"
        );
    }

    #[test]
    fn node_builtin_aliases_are_canonicalized_before_manifest_serialization() {
        let mut input = base_input(ProfileMode::HybridCandidate, None);
        let module = initial_node_module_definition("module", &["isBuiltin".to_owned()]).unwrap();
        input.module_graph.roots.insert(module.specifier.clone());
        input.module_graph.runtime_imports.push(ModuleReference {
            from: APPLICATION_MODULE_SENTINEL.to_owned(),
            specifier: module.specifier.clone(),
            imported_names: BTreeSet::from(["isBuiltin".to_owned()]),
        });
        input.module_graph.modules.push(module);
        let mut manifest = build_manifest(input).unwrap();
        let node = manifest
            .module_graph
            .included_modules
            .iter_mut()
            .find(|item| item.specifier == "node:module")
            .unwrap();
        node.specifier = "module".to_owned();
        manifest.module_graph.roots.remove("node:module");
        manifest.module_graph.roots.insert("module".to_owned());
        manifest.module_graph.runtime_imports[0].specifier = "module".to_owned();
        assert!(
            manifest.validate_contract().is_err(),
            "Node builtin aliases must not survive as non-canonical manifest module identities"
        );
    }

    #[test]
    fn node_capabilities_and_native_service_requirements_remain_separate() {
        use ogma_node_compat::{
            AdapterAvailability, BuiltinExportMetadata, BuiltinOwner, CapabilityRequirement,
            NativeRequirementId,
        };
        let mut registry = BuiltinRegistry::initial();
        let export = BuiltinExportMetadata::new(
            "read",
            BuiltinOwner::NodeHost,
            Some(CapabilityRequirement::new("storage.read").unwrap()),
            Some(NativeRequirementId::new("native.storage.read").unwrap()),
            ImplementationStatus::Supported,
            AdapterAvailability::Available,
        )
        .unwrap();
        registry
            .register("node:custom-storage", &[], vec![export])
            .unwrap();
        let module =
            node_module_definition(&registry, "node:custom-storage", &["read".to_owned()]).unwrap();
        assert_eq!(
            module.required_capabilities,
            ["storage.read".to_owned()].into_iter().collect()
        );
        assert_eq!(
            module.native_requirements,
            ["native.storage.read".to_owned()].into_iter().collect()
        );
        assert!(
            module
                .required_capabilities
                .iter()
                .all(|value| !value.starts_with("native."))
        );
    }

    #[test]
    fn builder_rejects_ogmb_bytes_from_a_different_function() {
        let mut input = base_input(ProfileMode::InterpreterOnly, None);
        let dynamic = input
            .functions
            .iter()
            .find(|item| item.function_name == "dynamicFallback")
            .unwrap()
            .clone();
        let other_bytes = input
            .portable_artifacts
            .iter()
            .find(|item| item.function_id != dynamic.function_id)
            .unwrap()
            .bytes
            .clone();
        let selected_artifact = input
            .portable_artifacts
            .iter_mut()
            .find(|item| item.id == dynamic.portable_artifact_id)
            .unwrap();
        selected_artifact.bytes = other_bytes;

        assert!(
            build_manifest(input).is_err(),
            "manifest producer must bind the verified OGMB payload to its embedded function id/name"
        );
    }

    #[test]
    fn artifact_loader_rejects_rehashed_ogmb_bytes_from_a_different_function() {
        let input = base_input(ProfileMode::InterpreterOnly, None);
        let mut manifest = build_manifest(input.clone()).unwrap();
        let dynamic = manifest
            .functions
            .iter()
            .find(|item| item.function_name == "dynamicFallback")
            .unwrap()
            .clone();
        let wrong_bytes = input
            .portable_artifacts
            .iter()
            .find(|item| item.function_id != dynamic.function_id)
            .unwrap()
            .bytes
            .clone();
        let artifact = manifest
            .portable_artifacts
            .iter_mut()
            .find(|item| item.id == dynamic.portable_fallback_artifact_id)
            .unwrap();
        let relative_path = artifact.relative_path.clone();
        artifact.size_bytes = wrong_bytes.len() as u64;
        artifact.sha256 = sha256_hex(&wrong_bytes);

        let directory = TempArtifactDirectory::create();
        let manifest_path = write_artifact_bundle(&input, &manifest, directory.path());
        fs::write(directory.path().join(relative_path), wrong_bytes).unwrap();

        assert!(
            validate_manifest_path(&manifest_path).is_err(),
            "loader must reject a different valid OGMB even when its replacement digest and size match"
        );
    }

    #[test]
    fn application_source_sentinel_cannot_be_a_host_module_identity() {
        let mut input = base_input(ProfileMode::InterpreterOnly, None);
        let module = HostModuleDefinition::host(
            APPLICATION_MODULE_SENTINEL,
            "1.0.0",
            BTreeSet::new(),
            BTreeSet::new(),
            BTreeSet::new(),
            BTreeSet::new(),
            BTreeSet::new(),
        );
        input.module_graph.roots.insert(module.specifier.clone());
        input.module_graph.modules.push(module);
        assert!(
            build_manifest(input).is_err(),
            "the application reference source sentinel cannot also identify a host module"
        );
    }

    #[test]
    fn portable_fallback_name_must_match_module_local_function_identity() {
        let mut input = base_input(ProfileMode::InterpreterOnly, None);
        input.portable_artifacts[0].function_name = "forged-name".to_owned();
        assert!(
            build_manifest(input).is_err(),
            "manifest producer must reject a fallback whose function name disagrees with its selection"
        );

        let mut manifest = build_manifest(base_input(ProfileMode::InterpreterOnly, None)).unwrap();
        manifest.portable_artifacts[0].function_name = "forged-name".to_owned();
        assert!(
            manifest.validate_contract().is_err(),
            "manifest loader must reject a fallback whose function name disagrees with its selection"
        );
    }

    #[test]
    fn retained_host_modules_require_non_empty_specifiers_versions_and_dependencies() {
        let mut input = base_input(ProfileMode::InterpreterOnly, None);
        let module = HostModuleDefinition::host(
            "ogma:versioned-host",
            "1.0.0",
            BTreeSet::new(),
            BTreeSet::new(),
            BTreeSet::new(),
            BTreeSet::new(),
            BTreeSet::new(),
        );
        input.module_graph.roots.insert(module.specifier.clone());
        input.module_graph.modules.push(module);
        let mut manifest = build_manifest(input).unwrap();

        manifest.module_graph.included_modules[0].version.clear();
        assert!(
            manifest.validate_contract().is_err(),
            "manifest loader must reject a retained host module without a version"
        );

        let mut manifest = {
            let mut input = base_input(ProfileMode::InterpreterOnly, None);
            let module = HostModuleDefinition::host(
                "ogma:versioned-host",
                "1.0.0",
                BTreeSet::new(),
                BTreeSet::new(),
                BTreeSet::new(),
                BTreeSet::new(),
                BTreeSet::new(),
            );
            input.module_graph.roots.insert(module.specifier.clone());
            input.module_graph.modules.push(module);
            build_manifest(input).unwrap()
        };
        manifest.module_graph.included_modules[0]
            .dependencies
            .insert(String::new());
        assert!(
            manifest.validate_contract().is_err(),
            "manifest loader must reject an empty declared dependency"
        );
    }

    #[test]
    fn host_module_capabilities_and_native_services_use_separate_namespaces() {
        let mut valid = base_input(ProfileMode::InterpreterOnly, None);
        let valid_module = HostModuleDefinition::host(
            "ogma:valid-host",
            "1.0.0",
            BTreeSet::new(),
            BTreeSet::new(),
            BTreeSet::new(),
            BTreeSet::from(["storage.read".to_owned()]),
            BTreeSet::from(["native.storage.read".to_owned()]),
        );
        valid
            .module_graph
            .roots
            .insert(valid_module.specifier.clone());
        valid.module_graph.modules.push(valid_module);
        valid
            .module_graph
            .granted_capabilities
            .insert("storage.read".to_owned());
        valid.module_graph.enabled_native_requirements =
            BTreeSet::from(["native.storage.read".to_owned()]);
        valid.module_graph.native_provider_plan = Some(native_provider_plan(BTreeSet::from([
            "native.storage.read".to_owned(),
        ])));
        let runtime_profile = runtime_component_profile();
        valid
            .feature_flags
            .extend(runtime_profile.feature_flags.iter().cloned());
        valid.runtime_component_profile = Some(runtime_profile);
        assert!(build_manifest(valid).is_ok());

        let mut invalid_capability = base_input(ProfileMode::InterpreterOnly, None);
        let capability_module = HostModuleDefinition::host(
            "ogma:invalid-host-capability",
            "1.0.0",
            BTreeSet::new(),
            BTreeSet::new(),
            BTreeSet::new(),
            BTreeSet::from(["native.storage.read".to_owned()]),
            BTreeSet::new(),
        );
        invalid_capability
            .module_graph
            .roots
            .insert(capability_module.specifier.clone());
        invalid_capability
            .module_graph
            .modules
            .push(capability_module);
        invalid_capability
            .module_graph
            .granted_capabilities
            .insert("native.storage.read".to_owned());
        assert!(
            build_manifest(invalid_capability).is_err(),
            "native service IDs cannot be smuggled through host capability grants"
        );

        let mut invalid_capability_whitespace = base_input(ProfileMode::InterpreterOnly, None);
        let capability_module = HostModuleDefinition::host(
            "ogma:invalid-host-capability-whitespace",
            "1.0.0",
            BTreeSet::new(),
            BTreeSet::new(),
            BTreeSet::new(),
            BTreeSet::from(["storage.read permission".to_owned()]),
            BTreeSet::new(),
        );
        invalid_capability_whitespace
            .module_graph
            .roots
            .insert(capability_module.specifier.clone());
        invalid_capability_whitespace
            .module_graph
            .modules
            .push(capability_module);
        invalid_capability_whitespace
            .module_graph
            .granted_capabilities
            .insert("storage.read permission".to_owned());
        assert!(
            build_manifest(invalid_capability_whitespace).is_err(),
            "host capability identifiers must follow the canonical no-whitespace grammar"
        );

        let mut invalid_native = base_input(ProfileMode::InterpreterOnly, None);
        let native_module = HostModuleDefinition::host(
            "ogma:invalid-host-native",
            "1.0.0",
            BTreeSet::new(),
            BTreeSet::new(),
            BTreeSet::new(),
            BTreeSet::new(),
            BTreeSet::from(["storage.read".to_owned()]),
        );
        invalid_native
            .module_graph
            .roots
            .insert(native_module.specifier.clone());
        invalid_native.module_graph.modules.push(native_module);
        assert!(
            build_manifest(invalid_native).is_err(),
            "native service IDs must use the native.* namespace"
        );

        let mut invalid_native_whitespace = base_input(ProfileMode::InterpreterOnly, None);
        let native_module = HostModuleDefinition::host(
            "ogma:invalid-host-native-whitespace",
            "1.0.0",
            BTreeSet::new(),
            BTreeSet::new(),
            BTreeSet::new(),
            BTreeSet::new(),
            BTreeSet::from(["native.storage read".to_owned()]),
        );
        invalid_native_whitespace
            .module_graph
            .roots
            .insert(native_module.specifier.clone());
        invalid_native_whitespace
            .module_graph
            .modules
            .push(native_module);
        assert!(
            build_manifest(invalid_native_whitespace).is_err(),
            "native service identifiers must follow the canonical no-whitespace grammar"
        );
    }

    #[test]
    fn native_entry_signatures_must_be_versioned() {
        let (bytes, symbol) = executable_object();
        let mut input = base_input(
            ProfileMode::HybridCandidate,
            Some(BackendCandidate::Cranelift),
        );
        enable_native_runtime_features(&mut input);
        input.target_triple = "x86_64-unknown-linux-gnu".to_owned();
        input.native_objects.push(NativeObjectInput {
            id: "candidate".to_owned(),
            relative_path: "native/candidate.o".to_owned(),
            bytes,
        });
        let function = input
            .functions
            .iter_mut()
            .find(|item| item.function_name == "nativeFallback")
            .unwrap();
        function.native_candidate = Some(NativeEntryCandidate {
            object_id: "candidate".to_owned(),
            symbol,
            calling_convention: "C".to_owned(),
            signature: "ogma.native.test".to_owned(),
        });
        function.selection_override = SelectionOverride::ForceNativeCandidate;
        assert!(
            build_manifest(input).is_err(),
            "native function ABIs must identify their signature version"
        );
    }

    #[test]
    fn filesystem_validation_rejects_tampered_artifacts_and_path_traversal() {
        let mut unsafe_input = base_input(ProfileMode::InterpreterOnly, None);
        unsafe_input.portable_artifacts[0].relative_path = "../escape.ogmb".to_owned();
        assert!(build_manifest(unsafe_input).is_err());
        assert!(!is_safe_relative_path("../escape.o"));
        assert!(!is_safe_relative_path("native\\escape.o"));
        assert!(!is_safe_relative_path("/absolute.o"));
        assert!(!is_safe_relative_path("./native/escape.o"));
        assert!(!is_safe_relative_path("native/./escape.o"));
        assert!(!is_safe_relative_path("native//escape.o"));
        assert!(!is_safe_relative_path("native/escape.o/"));

        let portable_input = base_input(ProfileMode::InterpreterOnly, None);
        let portable_manifest = build_manifest(portable_input.clone()).unwrap();
        let portable_directory = TempArtifactDirectory::create();
        let portable_manifest_path = write_artifact_bundle(
            &portable_input,
            &portable_manifest,
            portable_directory.path(),
        );
        assert_eq!(
            validate_manifest_path(&portable_manifest_path).unwrap(),
            portable_manifest
        );
        let portable_path = portable_directory
            .path()
            .join(&portable_input.portable_artifacts[0].relative_path);
        let mut tampered_ogmb = fs::read(&portable_path).unwrap();
        tampered_ogmb[0] ^= 0x01;
        fs::write(portable_path, tampered_ogmb).unwrap();
        assert!(
            validate_manifest_path(&portable_manifest_path).is_err(),
            "tampered OGMB bytes must fail before execution"
        );

        let (object_bytes, symbol) = executable_object();
        let mut hybrid_input = base_input(
            ProfileMode::HybridCandidate,
            Some(BackendCandidate::Cranelift),
        );
        enable_native_runtime_features(&mut hybrid_input);
        hybrid_input.target_triple = "x86_64-unknown-linux-gnu".to_owned();
        hybrid_input.native_objects.push(NativeObjectInput {
            id: "native".to_owned(),
            relative_path: "native/test.o".to_owned(),
            bytes: object_bytes,
        });
        let native_function = hybrid_input
            .functions
            .iter_mut()
            .find(|item| item.function_name == "nativeFallback")
            .unwrap();
        native_function.native_candidate = Some(NativeEntryCandidate {
            object_id: "native".to_owned(),
            symbol,
            calling_convention: "C".to_owned(),
            signature: "ogma.native.test.v1".to_owned(),
        });
        native_function.selection_override = SelectionOverride::ForceNativeCandidate;
        let hybrid_manifest = build_manifest(hybrid_input.clone()).unwrap();
        let hybrid_directory = TempArtifactDirectory::create();
        let hybrid_manifest_path =
            write_artifact_bundle(&hybrid_input, &hybrid_manifest, hybrid_directory.path());
        assert_eq!(
            validate_manifest_path(&hybrid_manifest_path).unwrap(),
            hybrid_manifest
        );
        let native_path = hybrid_directory.path().join("native/test.o");
        let mut tampered_object = fs::read(&native_path).unwrap();
        tampered_object[0] ^= 0x01;
        fs::write(native_path, tampered_object).unwrap();
        assert!(
            validate_manifest_path(&hybrid_manifest_path).is_err(),
            "tampered native object bytes must fail before linking"
        );
    }
}
