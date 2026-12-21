//! Versioned, fail-closed registry for trusted statically linked Rust Native Providers.
//!
//! Provider selection is build metadata. Calls still use the existing HostFunctionRegistry
//! and versioned Ogma ABI; this module does not create a second dispatch table or grant
//! capabilities.

use std::any::Any;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use crate::{HostFunctionRegistry, HostFunctionSlot, HostRegistrationError, OgmaAbiVersion};

/// Current Native Provider descriptor contract version.
pub const NATIVE_PROVIDER_DESCRIPTOR_VERSION: u16 = 1;
/// Maximum number of logical requirements in one resolved provider closure.
pub const MAX_NATIVE_PROVIDER_CLOSURE: usize = 4096;
/// Maximum transitive provider requirement depth.
pub const MAX_NATIVE_PROVIDER_DEPTH: usize = 256;

/// Versioned descriptor for one trusted Rust Provider compiled into a host application.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NativeProviderDescriptorV1 {
    /// Descriptor schema version.
    pub descriptor_version: u16,
    /// Stable implementation identity, for example `ogma.crypto.rust`.
    pub provider_id: String,
    /// Stable semantic version of this provider implementation.
    pub version: String,
    /// OGM ABI major supported by this provider.
    pub abi_major: u16,
    /// Lowest OGM ABI minor supported by this provider.
    pub minimum_abi_minor: u16,
    /// Highest OGM ABI minor supported by this provider.
    pub maximum_abi_minor: u16,
    /// Rust target triples on which this provider is compiled and supported.
    pub supported_targets: BTreeSet<String>,
    /// Logical Native requirement IDs implemented by this provider.
    pub provides: BTreeSet<String>,
    /// Logical Native requirement IDs consumed by this provider.
    pub requires: BTreeSet<String>,
    /// Exact Cargo package ID from the host's Cargo-resolved metadata.
    pub cargo_package_id: String,
    /// Exact Cargo library target name implementing this provider.
    pub cargo_target_name: String,
    /// Cargo features that must be enabled on the resolved provider package.
    pub required_cargo_features: BTreeSet<String>,
}

impl NativeProviderDescriptorV1 {
    /// Creates a version-1 descriptor. Call `validate` before registration.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        provider_id: impl Into<String>,
        version: impl Into<String>,
        abi_major: u16,
        minimum_abi_minor: u16,
        maximum_abi_minor: u16,
        supported_targets: BTreeSet<String>,
        provides: BTreeSet<String>,
        requires: BTreeSet<String>,
        cargo_package_id: impl Into<String>,
        cargo_target_name: impl Into<String>,
        required_cargo_features: BTreeSet<String>,
    ) -> Self {
        Self {
            descriptor_version: NATIVE_PROVIDER_DESCRIPTOR_VERSION,
            provider_id: provider_id.into(),
            version: version.into(),
            abi_major,
            minimum_abi_minor,
            maximum_abi_minor,
            supported_targets,
            provides,
            requires,
            cargo_package_id: cargo_package_id.into(),
            cargo_target_name: cargo_target_name.into(),
            required_cargo_features,
        }
    }

    /// Validates the versioned descriptor contract and all stable identifiers.
    pub fn validate(&self) -> Result<(), NativeProviderError> {
        if self.descriptor_version != NATIVE_PROVIDER_DESCRIPTOR_VERSION {
            return Err(NativeProviderError::InvalidDescriptor(
                "unsupported descriptor version".to_owned(),
            ));
        }
        if !valid_provider_id(&self.provider_id) {
            return Err(NativeProviderError::InvalidDescriptor(
                "provider ID is malformed".to_owned(),
            ));
        }
        if !valid_semver(&self.version) {
            return Err(NativeProviderError::InvalidDescriptor(
                "provider version must be a valid semantic version".to_owned(),
            ));
        }
        if self.abi_major == 0 || self.minimum_abi_minor > self.maximum_abi_minor {
            return Err(NativeProviderError::InvalidDescriptor(
                "ABI major/range is invalid".to_owned(),
            ));
        }
        if self.supported_targets.is_empty()
            || self
                .supported_targets
                .iter()
                .any(|target| !valid_target(target))
        {
            return Err(NativeProviderError::InvalidDescriptor(
                "at least one valid target triple is required".to_owned(),
            ));
        }
        if self.provides.is_empty()
            || self.provides.iter().any(|id| !valid_native_requirement(id))
            || self.requires.iter().any(|id| !valid_native_requirement(id))
        {
            return Err(NativeProviderError::InvalidDescriptor(
                "provided and required IDs must use the native.* namespace".to_owned(),
            ));
        }
        if self.provides.iter().any(|id| self.requires.contains(id)) {
            return Err(NativeProviderError::InvalidDescriptor(
                "a provider cannot require a Native service that it also provides".to_owned(),
            ));
        }
        if self.cargo_package_id.is_empty()
            || self.cargo_package_id.contains('\0')
            || self.cargo_package_id.chars().any(char::is_whitespace)
            || !valid_cargo_target_name(&self.cargo_target_name)
            || self
                .required_cargo_features
                .iter()
                .any(|feature| !valid_cargo_feature(feature))
        {
            return Err(NativeProviderError::InvalidDescriptor(
                "Cargo package provenance, target or feature identifier is invalid".to_owned(),
            ));
        }
        Ok(())
    }
}

/// One Cargo library target from the host's resolved Cargo metadata.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CargoProviderTarget {
    /// Cargo target name.
    pub name: String,
    /// Cargo crate types (for example `lib` or `staticlib`).
    pub crate_types: BTreeSet<String>,
}

/// One package node from target-filtered `cargo metadata`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CargoResolvedPackage {
    /// Exact Cargo package ID, including source and version identity.
    pub id: String,
    /// Cargo package name.
    pub name: String,
    /// Resolved package version.
    pub version: String,
    /// Cargo source URL/identity, or `None` for a local workspace package.
    pub source: Option<String>,
    /// Features enabled by Cargo feature unification for this target.
    pub enabled_features: BTreeSet<String>,
    /// Targets declared by this Cargo package.
    pub targets: Vec<CargoProviderTarget>,
    /// Normal dependency edges to other resolved package IDs; build/dev-only edges are excluded.
    pub dependencies: BTreeSet<String>,
}

/// Target-specific Cargo package graph supplied by `cargo metadata`.
///
/// The graph is an observation of Cargo's result, not a resolver. Only packages
/// present in this graph may satisfy a provider descriptor.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CargoResolvedGraph {
    target_triple: String,
    host_roots: BTreeSet<String>,
    packages: BTreeMap<String, CargoResolvedPackage>,
}

impl CargoResolvedGraph {
    /// Creates a target-filtered graph from Cargo metadata package nodes.
    ///
    /// `host_roots` identifies the selected application/library package(s), not the
    /// workspace's entire member set. A provider must be reachable from these roots
    /// through normal Cargo dependencies; dev/build-only dependencies do not qualify.
    pub fn new(
        target_triple: impl Into<String>,
        host_roots: BTreeSet<String>,
        packages: Vec<CargoResolvedPackage>,
    ) -> Result<Self, NativeProviderError> {
        let target_triple = target_triple.into();
        if !valid_target(&target_triple) {
            return Err(NativeProviderError::InvalidCargoGraph(
                "Cargo metadata target triple is invalid".to_owned(),
            ));
        }
        let mut indexed = BTreeMap::new();
        for package in packages {
            if package.id.is_empty()
                || package.name.is_empty()
                || !valid_semver(&package.version)
                || package.id.contains('\0')
                || package.id.chars().any(char::is_whitespace)
            {
                return Err(NativeProviderError::InvalidCargoGraph(
                    "Cargo package ID, name or version is malformed".to_owned(),
                ));
            }
            if package.targets.iter().any(|target| {
                !valid_cargo_target_name(&target.name)
                    || target.crate_types.is_empty()
                    || target.crate_types.iter().any(|kind| {
                        !matches!(
                            kind.as_str(),
                            "lib" | "staticlib" | "cdylib" | "dylib" | "bin" | "proc-macro"
                        )
                    })
            }) {
                return Err(NativeProviderError::InvalidCargoGraph(
                    "Cargo target metadata is malformed".to_owned(),
                ));
            }
            let id = package.id.clone();
            if indexed.insert(id, package).is_some() {
                return Err(NativeProviderError::InvalidCargoGraph(
                    "Cargo metadata contains duplicate package IDs".to_owned(),
                ));
            }
        }
        if host_roots.is_empty()
            || host_roots.iter().any(|root| !indexed.contains_key(root))
            || indexed.values().any(|package| {
                package
                    .dependencies
                    .iter()
                    .any(|dependency| !indexed.contains_key(dependency))
            })
        {
            return Err(NativeProviderError::InvalidCargoGraph(
                "host roots or normal dependency edges reference missing Cargo packages".to_owned(),
            ));
        }
        Ok(Self {
            target_triple,
            host_roots,
            packages: indexed,
        })
    }

    /// Returns the target triple used to filter Cargo's resolved graph.
    #[must_use]
    pub fn target_triple(&self) -> &str {
        &self.target_triple
    }

    /// Returns the exact package record by Cargo package ID.
    #[must_use]
    pub fn package(&self, package_id: &str) -> Option<&CargoResolvedPackage> {
        self.packages.get(package_id)
    }

    fn package_is_linked_from_host(&self, package_id: &str) -> bool {
        let mut pending = self.host_roots.iter().cloned().collect::<Vec<_>>();
        let mut visited = BTreeSet::new();
        while let Some(current) = pending.pop() {
            if !visited.insert(current.clone()) {
                continue;
            }
            if current == package_id {
                return true;
            }
            if let Some(package) = self.packages.get(&current) {
                pending.extend(package.dependencies.iter().cloned());
            }
        }
        false
    }
}

/// Selected provider provenance observed in the Cargo-resolved graph.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NativeProviderCargoProvenance {
    /// Exact Cargo package ID.
    pub package_id: String,
    /// Cargo package name.
    pub package_name: String,
    /// Cargo-resolved version.
    pub version: String,
    /// Cargo source identity, or `None` for a local workspace package.
    pub source: Option<String>,
    /// Features enabled by Cargo for the selected target.
    pub enabled_features: BTreeSet<String>,
}

/// One provider selected into the immutable build plan.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NativeProviderPlanEntry {
    /// Stable provider ID.
    pub provider_id: String,
    /// Provider semantic version.
    pub version: String,
    /// OGM ABI major supported by the provider.
    pub abi_major: u16,
    /// Minimum supported OGM ABI minor.
    pub minimum_abi_minor: u16,
    /// Maximum supported OGM ABI minor.
    pub maximum_abi_minor: u16,
    /// Target triples declared by the Provider descriptor.
    pub supported_targets: BTreeSet<String>,
    /// Logical Native requirements implemented by this Provider.
    pub provides: BTreeSet<String>,
    /// Logical Native requirements consumed by this Provider.
    pub requires: BTreeSet<String>,
    /// Cargo features declared as required by the Provider descriptor.
    pub required_cargo_features: BTreeSet<String>,
    /// Cargo package provenance.
    pub cargo: NativeProviderCargoProvenance,
    /// Cargo library target included for this provider.
    pub cargo_target_name: String,
    /// Cargo crate types for the included native artifact.
    pub artifact_crate_types: BTreeSet<String>,
}

/// Requirement-to-provider mapping in the resolved transitive closure.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NativeRequirementProviderMapping {
    /// Logical Native requirement ID.
    pub requirement_id: String,
    /// Selected provider ID.
    pub provider_id: String,
}

/// Immutable deterministic Native Provider closure for one application target.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NativeProviderBuildPlan {
    target_triple: String,
    runtime_abi_major: u16,
    runtime_abi_minor: u16,
    root_requirements: Vec<String>,
    mappings: Vec<NativeRequirementProviderMapping>,
    providers: Vec<NativeProviderPlanEntry>,
}

impl NativeProviderBuildPlan {
    /// Target triple for which this provider closure was resolved.
    #[must_use]
    pub fn target_triple(&self) -> &str {
        &self.target_triple
    }

    /// Runtime ABI major used during compatibility validation.
    #[must_use]
    pub const fn runtime_abi_major(&self) -> u16 {
        self.runtime_abi_major
    }

    /// Runtime ABI minor used during compatibility validation.
    #[must_use]
    pub const fn runtime_abi_minor(&self) -> u16 {
        self.runtime_abi_minor
    }

    /// Logical requirements declared by the retained Host Module closure.
    #[must_use]
    pub fn root_requirements(&self) -> &[String] {
        &self.root_requirements
    }

    /// Complete deterministic requirement mapping, including transitive requirements.
    #[must_use]
    pub fn mappings(&self) -> &[NativeRequirementProviderMapping] {
        &self.mappings
    }

    /// Unique providers selected for the transitive closure, sorted by provider ID.
    #[must_use]
    pub fn providers(&self) -> &[NativeProviderPlanEntry] {
        &self.providers
    }
}

/// Registered provider catalogue. Registration never grants a capability.
#[derive(Default)]
pub struct NativeProviderRegistry {
    providers: BTreeMap<String, NativeProviderDescriptorV1>,
    implementations: BTreeMap<String, Rc<dyn Any>>,
    service_bindings: BTreeMap<(String, String), Vec<HostFunctionSlot>>,
    runtime_registry_id: Option<u64>,
}

impl std::fmt::Debug for NativeProviderRegistry {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("NativeProviderRegistry")
            .field("provider_ids", &self.providers.keys().collect::<Vec<_>>())
            .field(
                "implementation_provider_ids",
                &self.implementations.keys().collect::<Vec<_>>(),
            )
            .field(
                "service_bindings",
                &self.service_bindings.keys().collect::<Vec<_>>(),
            )
            .field("runtime_registry_id", &self.runtime_registry_id)
            .finish()
    }
}

struct ProviderResolutionState<'a> {
    explicit_selections: &'a BTreeMap<String, String>,
    runtime_abi: OgmaAbiVersion,
    cargo: &'a CargoResolvedGraph,
    active: Vec<String>,
    mappings: BTreeMap<String, String>,
    selected: BTreeMap<String, NativeProviderPlanEntry>,
}

impl NativeProviderRegistry {
    /// Registers one trusted statically linked provider descriptor.
    pub fn register(
        &mut self,
        descriptor: NativeProviderDescriptorV1,
    ) -> Result<(), NativeProviderError> {
        descriptor.validate()?;
        if self.providers.contains_key(&descriptor.provider_id) {
            return Err(NativeProviderError::DuplicateProviderId(
                descriptor.provider_id,
            ));
        }
        self.providers
            .insert(descriptor.provider_id.clone(), descriptor);
        Ok(())
    }

    /// Returns registered descriptors in stable provider-ID order.
    pub fn providers(&self) -> impl Iterator<Item = &NativeProviderDescriptorV1> {
        self.providers.values()
    }

    /// Registers the single Rust service object owned by this Provider.
    ///
    /// Host Function callbacks should capture a clone of the same `Rc`; direct Rust
    /// consumers retrieve that object with `provider_implementation`.
    pub fn register_provider_implementation<T: Any>(
        &mut self,
        provider_id: &str,
        implementation: Rc<T>,
    ) -> Result<(), NativeProviderError> {
        if !self.providers.contains_key(provider_id) {
            return Err(NativeProviderError::ProviderNotRegistered(
                provider_id.to_owned(),
            ));
        }
        if self.implementations.contains_key(provider_id) {
            return Err(NativeProviderError::DuplicateProviderImplementation(
                provider_id.to_owned(),
            ));
        }
        self.implementations
            .insert(provider_id.to_owned(), implementation);
        Ok(())
    }

    /// Returns whether a concrete Rust implementation is registered for this provider.
    #[must_use]
    pub fn has_provider_implementation(&self, provider_id: &str) -> bool {
        self.implementations.contains_key(provider_id)
    }

    /// Returns a typed clone of the Provider's shared Rust service object.
    pub fn provider_implementation<T: Any>(
        &self,
        provider_id: &str,
    ) -> Result<Rc<T>, NativeProviderError> {
        let implementation = self.implementations.get(provider_id).ok_or_else(|| {
            NativeProviderError::ProviderImplementationNotRegistered(provider_id.to_owned())
        })?;
        Rc::downcast::<T>(implementation.clone()).map_err(|_| {
            NativeProviderError::ProviderImplementationTypeMismatch(provider_id.to_owned())
        })
    }

    /// Binds an already-registered Host Function slot to one logical service implemented
    /// by a provider. The slot remains owned by the existing HostFunctionRegistry.
    ///
    /// The same slot may be bound to multiple requirements or exposed by multiple
    /// Host Module/API surfaces for one provider; a slot cannot be claimed by another
    /// provider, so provider lifecycle cleanup remains unambiguous. No callback or
    /// function table is duplicated.
    pub fn bind_service(
        &mut self,
        host_registry: &HostFunctionRegistry,
        provider_id: &str,
        requirement_id: &str,
        slots: Vec<HostFunctionSlot>,
    ) -> Result<(), NativeProviderError> {
        let provider = self
            .providers
            .get(provider_id)
            .ok_or_else(|| NativeProviderError::ProviderNotRegistered(provider_id.to_owned()))?;
        if !self.implementations.contains_key(provider_id) {
            return Err(NativeProviderError::ProviderImplementationNotRegistered(
                provider_id.to_owned(),
            ));
        }
        for slot in &slots {
            for ((existing_provider_id, _), existing_slots) in &self.service_bindings {
                if existing_provider_id != provider_id && existing_slots.contains(slot) {
                    return Err(NativeProviderError::HostSlotBoundToDifferentProvider {
                        provider_id: provider_id.to_owned(),
                        existing_provider_id: existing_provider_id.clone(),
                    });
                }
            }
        }
        if !provider.provides.contains(requirement_id) {
            return Err(NativeProviderError::ProviderDoesNotProvide {
                requirement: requirement_id.to_owned(),
                provider_id: provider_id.to_owned(),
            });
        }
        if slots.is_empty() {
            return Err(NativeProviderError::EmptyServiceBinding {
                provider_id: provider_id.to_owned(),
                requirement: requirement_id.to_owned(),
            });
        }
        let registry_id = host_registry.registry_id();
        if self
            .runtime_registry_id
            .is_some_and(|registered| registered != registry_id)
        {
            return Err(NativeProviderError::HostRegistryMismatch);
        }
        let mut seen = BTreeSet::new();
        for slot in &slots {
            if !seen.insert((slot.registry_id, slot.slot_index, slot.slot_generation)) {
                return Err(NativeProviderError::DuplicateServiceSlot {
                    provider_id: provider_id.to_owned(),
                    requirement: requirement_id.to_owned(),
                });
            }
            host_registry
                .validate_slot(*slot)
                .map_err(NativeProviderError::HostRegistration)?;
        }
        let key = (provider_id.to_owned(), requirement_id.to_owned());
        if self.service_bindings.contains_key(&key) {
            return Err(NativeProviderError::DuplicateServiceBinding {
                provider_id: provider_id.to_owned(),
                requirement: requirement_id.to_owned(),
            });
        }
        self.runtime_registry_id = Some(registry_id);
        self.service_bindings.insert(key, slots);
        Ok(())
    }

    /// Returns the existing Host Function slots for a provider service after checking
    /// registry identity, owner thread and generation. Callers can expose the same slots
    /// to several Host Modules without registering another Rust callback.
    pub fn service_slots(
        &self,
        host_registry: &HostFunctionRegistry,
        provider_id: &str,
        requirement_id: &str,
    ) -> Result<&[HostFunctionSlot], NativeProviderError> {
        let provider = self
            .providers
            .get(provider_id)
            .ok_or_else(|| NativeProviderError::ProviderNotRegistered(provider_id.to_owned()))?;
        if !self.implementations.contains_key(provider_id) {
            return Err(NativeProviderError::ProviderImplementationNotRegistered(
                provider_id.to_owned(),
            ));
        }
        if !provider.provides.contains(requirement_id) {
            return Err(NativeProviderError::ProviderDoesNotProvide {
                requirement: requirement_id.to_owned(),
                provider_id: provider_id.to_owned(),
            });
        }
        if self.runtime_registry_id != Some(host_registry.registry_id()) {
            return Err(NativeProviderError::HostRegistryMismatch);
        }
        let slots = self
            .service_bindings
            .get(&(provider_id.to_owned(), requirement_id.to_owned()))
            .ok_or_else(|| NativeProviderError::ServiceNotBound {
                provider_id: provider_id.to_owned(),
                requirement: requirement_id.to_owned(),
            })?;
        for slot in slots {
            host_registry
                .validate_slot(*slot)
                .map_err(NativeProviderError::HostRegistration)?;
        }
        Ok(slots)
    }

    /// Removes a provider descriptor and its service bindings.
    ///
    /// Returns slots no longer referenced by any provider binding. The caller remains
    /// responsible for unregistering those slots through HostFunctionRegistry, which
    /// preserves its Busy/owner-thread/generation cleanup guarantees.
    pub fn unregister_provider(
        &mut self,
        provider_id: &str,
    ) -> Result<Vec<HostFunctionSlot>, NativeProviderError> {
        if self.providers.remove(provider_id).is_none() {
            return Err(NativeProviderError::ProviderNotRegistered(
                provider_id.to_owned(),
            ));
        }
        self.implementations.remove(provider_id);
        let removed_keys = self
            .service_bindings
            .keys()
            .filter(|(registered_provider, _)| registered_provider == provider_id)
            .cloned()
            .collect::<Vec<_>>();
        let mut candidates = Vec::new();
        for key in removed_keys {
            if let Some(slots) = self.service_bindings.remove(&key) {
                candidates.extend(slots);
            }
        }
        let still_bound = self
            .service_bindings
            .values()
            .flat_map(|slots| slots.iter())
            .map(|slot| (slot.registry_id, slot.slot_index, slot.slot_generation))
            .collect::<BTreeSet<_>>();
        candidates.sort_by_key(|slot| (slot.registry_id, slot.slot_index, slot.slot_generation));
        candidates.dedup_by_key(|slot| (slot.registry_id, slot.slot_index, slot.slot_generation));
        candidates.retain(|slot| {
            !still_bound.contains(&(slot.registry_id, slot.slot_index, slot.slot_generation))
        });
        if self.service_bindings.is_empty() {
            self.runtime_registry_id = None;
        }
        Ok(candidates)
    }

    /// Resolves root requirements to one compatible compiled provider each.
    ///
    /// If multiple compatible providers implement a requirement, the caller must
    /// supply an explicit requirement-to-provider selection. Cargo metadata is
    /// authoritative: a registered descriptor absent from the resolved target graph
    /// is unavailable and cannot be selected.
    pub fn resolve(
        &self,
        root_requirements: &BTreeSet<String>,
        explicit_selections: &BTreeMap<String, String>,
        runtime_abi: OgmaAbiVersion,
        cargo: &CargoResolvedGraph,
    ) -> Result<NativeProviderBuildPlan, NativeProviderError> {
        self.resolve_internal(root_requirements, explicit_selections, runtime_abi, cargo)
    }

    fn resolve_internal(
        &self,
        root_requirements: &BTreeSet<String>,
        explicit_selections: &BTreeMap<String, String>,
        runtime_abi: OgmaAbiVersion,
        cargo: &CargoResolvedGraph,
    ) -> Result<NativeProviderBuildPlan, NativeProviderError> {
        for requirement in root_requirements {
            if !valid_native_requirement(requirement) {
                return Err(NativeProviderError::InvalidRequirementId(
                    requirement.clone(),
                ));
            }
        }
        for requirement in explicit_selections.keys() {
            if !valid_native_requirement(requirement) {
                return Err(NativeProviderError::InvalidRequirementId(
                    requirement.clone(),
                ));
            }
        }
        if root_requirements.len() > MAX_NATIVE_PROVIDER_CLOSURE {
            return Err(NativeProviderError::ClosureTooLarge);
        }

        let mut state = ProviderResolutionState {
            explicit_selections,
            runtime_abi,
            cargo,
            active: Vec::new(),
            mappings: BTreeMap::new(),
            selected: BTreeMap::new(),
        };
        for requirement in root_requirements {
            self.resolve_requirement(requirement, &mut state)?;
        }
        for requirement in explicit_selections.keys() {
            if !state.mappings.contains_key(requirement) {
                return Err(NativeProviderError::SelectionForUnrequestedRequirement(
                    requirement.clone(),
                ));
            }
        }

        let root_requirements = root_requirements.iter().cloned().collect();
        let mappings = state
            .mappings
            .into_iter()
            .map(
                |(requirement_id, provider_id)| NativeRequirementProviderMapping {
                    requirement_id,
                    provider_id,
                },
            )
            .collect();
        let providers = state.selected.into_values().collect::<Vec<_>>();
        let mut provider_by_artifact = BTreeMap::new();
        for provider in &providers {
            let artifact = (
                provider.cargo.package_id.as_str(),
                provider.cargo_target_name.as_str(),
            );
            if let Some(existing_provider_id) =
                provider_by_artifact.insert(artifact, provider.provider_id.as_str())
                && existing_provider_id != provider.provider_id
            {
                return Err(NativeProviderError::DuplicateProviderArtifact {
                    provider_id: provider.provider_id.clone(),
                    existing_provider_id: existing_provider_id.to_owned(),
                    package_id: provider.cargo.package_id.clone(),
                    target_name: provider.cargo_target_name.clone(),
                });
            }
        }
        Ok(NativeProviderBuildPlan {
            target_triple: cargo.target_triple.clone(),
            runtime_abi_major: runtime_abi.major,
            runtime_abi_minor: runtime_abi.minor,
            root_requirements,
            mappings,
            providers,
        })
    }

    fn resolve_requirement(
        &self,
        requirement: &str,
        state: &mut ProviderResolutionState<'_>,
    ) -> Result<(), NativeProviderError> {
        if state.active.iter().any(|item| item == requirement) {
            let start = state
                .active
                .iter()
                .position(|item| item == requirement)
                .unwrap_or(0);
            let mut cycle = state.active[start..].to_vec();
            cycle.push(requirement.to_owned());
            return Err(NativeProviderError::DependencyCycle(cycle));
        }
        if state.mappings.contains_key(requirement) {
            return Ok(());
        }
        if state.active.len() >= MAX_NATIVE_PROVIDER_DEPTH {
            return Err(NativeProviderError::DependencyDepthExceeded);
        }

        state.active.push(requirement.to_owned());
        let result = (|| {
            let provider = self.select_provider(
                requirement,
                state
                    .explicit_selections
                    .get(requirement)
                    .map(String::as_str),
                state.runtime_abi,
                state.cargo,
            )?;
            for dependency in &provider.requires {
                self.resolve_requirement(dependency, state)?;
            }
            if state.mappings.len() >= MAX_NATIVE_PROVIDER_CLOSURE {
                return Err(NativeProviderError::ClosureTooLarge);
            }
            let entry = provider_plan_entry(provider, state.cargo)?;
            state.selected.insert(provider.provider_id.clone(), entry);
            state
                .mappings
                .insert(requirement.to_owned(), provider.provider_id.clone());
            Ok(())
        })();
        state.active.pop();
        result
    }

    fn select_provider(
        &self,
        requirement: &str,
        explicit: Option<&str>,
        runtime_abi: OgmaAbiVersion,
        cargo: &CargoResolvedGraph,
    ) -> Result<&NativeProviderDescriptorV1, NativeProviderError> {
        let candidates = self
            .providers
            .values()
            .filter(|provider| provider.provides.contains(requirement))
            .collect::<Vec<_>>();
        if let Some(provider_id) = explicit {
            let provider = self.providers.get(provider_id).ok_or_else(|| {
                NativeProviderError::UnknownSelectedProvider {
                    requirement: requirement.to_owned(),
                    provider_id: provider_id.to_owned(),
                }
            })?;
            if !provider.provides.contains(requirement) {
                return Err(NativeProviderError::ProviderDoesNotProvide {
                    requirement: requirement.to_owned(),
                    provider_id: provider_id.to_owned(),
                });
            }
            validate_provider_compatibility(provider, runtime_abi, cargo)?;
            return Ok(provider);
        }
        if candidates.is_empty() {
            return Err(NativeProviderError::MissingProvider(requirement.to_owned()));
        }

        let mut compatible = Vec::new();
        let mut failures = Vec::new();
        for provider in candidates {
            match validate_provider_compatibility(provider, runtime_abi, cargo) {
                Ok(()) => compatible.push(provider),
                Err(error) => failures.push(error),
            }
        }
        match compatible.as_slice() {
            [provider] => Ok(*provider),
            [] => Err(preferred_compatibility_failure(requirement, failures)),
            providers => Err(NativeProviderError::AmbiguousProvider {
                requirement: requirement.to_owned(),
                candidates: providers
                    .iter()
                    .map(|provider| provider.provider_id.clone())
                    .collect(),
            }),
        }
    }
}

/// Stable, machine-readable Native Provider registration/resolution failures.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum NativeProviderError {
    /// Descriptor schema or field validation failed.
    InvalidDescriptor(String),
    /// Cargo graph supplied by the host is malformed.
    InvalidCargoGraph(String),
    /// A logical requirement does not use the reserved namespace.
    InvalidRequirementId(String),
    /// Provider ID is already registered.
    DuplicateProviderId(String),
    /// No registered provider implements the requirement.
    MissingProvider(String),
    /// More than one compatible provider exists without an explicit selection.
    AmbiguousProvider {
        /// Logical Native requirement with multiple compatible implementations.
        requirement: String,
        /// Candidate provider IDs in deterministic order.
        candidates: Vec<String>,
    },
    /// Provider ID supplied for a runtime binding is not registered.
    ProviderNotRegistered(String),
    /// Provider already owns a registered Rust service implementation object.
    DuplicateProviderImplementation(String),
    /// Provider has no registered Rust service implementation object.
    ProviderImplementationNotRegistered(String),
    /// Requested Rust service implementation type does not match the registered object.
    ProviderImplementationTypeMismatch(String),
    /// Host Function registry differs from the one used by existing service bindings.
    HostRegistryMismatch,
    /// A Host Function slot cannot be owned by more than one Provider.
    HostSlotBoundToDifferentProvider {
        /// Provider attempting to claim the slot.
        provider_id: String,
        /// Provider that already owns the slot.
        existing_provider_id: String,
    },
    /// Existing Host Function registration/owner-thread validation failed.
    HostRegistration(HostRegistrationError),
    /// Provider service was registered without any Host Function slots.
    EmptyServiceBinding {
        /// Provider whose service binding is empty.
        provider_id: String,
        /// Logical Native requirement being bound.
        requirement: String,
    },
    /// A provider service already has a binding.
    DuplicateServiceBinding {
        /// Provider whose service binding already exists.
        provider_id: String,
        /// Logical Native requirement already bound.
        requirement: String,
    },
    /// A Host Function slot was repeated in one service binding.
    DuplicateServiceSlot {
        /// Provider whose service binding repeats a slot.
        provider_id: String,
        /// Logical Native requirement being bound.
        requirement: String,
    },
    /// Provider service has no Host Function binding.
    ServiceNotBound {
        /// Provider whose service has no binding.
        provider_id: String,
        /// Logical Native requirement without a binding.
        requirement: String,
    },
    /// Explicitly selected provider ID is not registered.
    UnknownSelectedProvider {
        /// Logical Native requirement being resolved.
        requirement: String,
        /// Selected provider ID that is absent from the registry.
        provider_id: String,
    },
    /// Explicitly selected provider does not implement the requested service.
    ProviderDoesNotProvide {
        /// Logical Native requirement being resolved.
        requirement: String,
        /// Selected provider ID that does not implement the requirement.
        provider_id: String,
    },
    /// Provider ABI range does not include the current Runtime ABI.
    AbiMismatch {
        /// Provider whose ABI range is incompatible.
        provider_id: String,
        /// Runtime ABI major observed during resolution.
        actual_major: u16,
        /// Runtime ABI minor observed during resolution.
        actual_minor: u16,
    },
    /// Provider does not support the selected target triple.
    TargetMismatch {
        /// Provider whose target set excludes the selected target.
        provider_id: String,
        /// Selected Rust target triple.
        target: String,
    },
    /// Provider Cargo package is absent from Cargo's target-resolved graph.
    CargoPackageUnavailable {
        /// Provider whose package is unavailable.
        provider_id: String,
        /// Exact Cargo package ID expected by the descriptor.
        package_id: String,
    },
    /// Cargo package is present but is not reachable from the selected host roots.
    CargoPackageNotLinked {
        /// Provider whose package is not a host dependency.
        provider_id: String,
        /// Exact Cargo package ID that is not linked into the host graph.
        package_id: String,
    },
    /// Provider's Cargo library target is absent or is not statically linkable.
    CargoTargetUnavailable {
        /// Provider whose Cargo target is unavailable.
        provider_id: String,
        /// Expected Cargo target name.
        target_name: String,
    },
    /// Cargo feature unification did not enable the provider's required features.
    CargoFeaturesUnavailable {
        /// Provider whose required features are missing.
        provider_id: String,
        /// Missing feature names in deterministic order.
        missing: Vec<String>,
    },
    /// Different Provider IDs resolve to the same compiled Cargo library target.
    DuplicateProviderArtifact {
        /// Provider attempting to include an already-selected library target.
        provider_id: String,
        /// Provider that already selected this library target.
        existing_provider_id: String,
        /// Shared exact Cargo package ID.
        package_id: String,
        /// Shared Cargo library target name.
        target_name: String,
    },
    /// Provider dependency closure contains a cycle.
    DependencyCycle(Vec<String>),
    /// Explicit selection refers to a requirement outside the requested closure.
    SelectionForUnrequestedRequirement(String),
    /// Provider closure exceeds the supported number of root requirements.
    ClosureTooLarge,
    /// Provider transitive dependency depth exceeds the supported bound.
    DependencyDepthExceeded,
}

impl NativeProviderError {
    /// Stable diagnostic code for logs, tests and build tooling.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::InvalidDescriptor(_) => "invalid_descriptor",
            Self::InvalidCargoGraph(_) => "invalid_cargo_graph",
            Self::InvalidRequirementId(_) => "invalid_requirement_id",
            Self::DuplicateProviderId(_) => "duplicate_provider_id",
            Self::MissingProvider(_) => "missing_provider",
            Self::AmbiguousProvider { .. } => "ambiguous_provider",
            Self::ProviderNotRegistered(_) => "provider_not_registered",
            Self::DuplicateProviderImplementation(_) => "duplicate_provider_implementation",
            Self::ProviderImplementationNotRegistered(_) => {
                "provider_implementation_not_registered"
            }
            Self::ProviderImplementationTypeMismatch(_) => "provider_implementation_type_mismatch",
            Self::HostRegistryMismatch => "host_registry_mismatch",
            Self::HostSlotBoundToDifferentProvider { .. } => {
                "host_slot_bound_to_different_provider"
            }
            Self::HostRegistration(_) => "host_registration_error",
            Self::EmptyServiceBinding { .. } => "empty_service_binding",
            Self::DuplicateServiceBinding { .. } => "duplicate_service_binding",
            Self::DuplicateServiceSlot { .. } => "duplicate_service_slot",
            Self::ServiceNotBound { .. } => "service_not_bound",
            Self::UnknownSelectedProvider { .. } => "unknown_selected_provider",
            Self::ProviderDoesNotProvide { .. } => "provider_does_not_provide",
            Self::AbiMismatch { .. } => "abi_mismatch",
            Self::TargetMismatch { .. } => "target_mismatch",
            Self::CargoPackageUnavailable { .. } => "cargo_package_unavailable",
            Self::CargoPackageNotLinked { .. } => "cargo_package_not_linked",
            Self::CargoTargetUnavailable { .. } => "cargo_target_unavailable",
            Self::CargoFeaturesUnavailable { .. } => "cargo_features_unavailable",
            Self::DuplicateProviderArtifact { .. } => "duplicate_provider_artifact",
            Self::DependencyCycle(_) => "dependency_cycle",
            Self::SelectionForUnrequestedRequirement(_) => "selection_for_unrequested_requirement",
            Self::ClosureTooLarge => "closure_too_large",
            Self::DependencyDepthExceeded => "dependency_depth_exceeded",
        }
    }
}

impl std::fmt::Display for NativeProviderError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidDescriptor(detail) => {
                write!(formatter, "invalid Native Provider descriptor: {detail}")
            }
            Self::InvalidCargoGraph(detail) => {
                write!(formatter, "invalid Cargo-resolved graph: {detail}")
            }
            Self::InvalidRequirementId(id) => {
                write!(formatter, "invalid Native requirement ID {id:?}")
            }
            Self::DuplicateProviderId(id) => write!(formatter, "duplicate Native Provider ID {id}"),
            Self::MissingProvider(id) => {
                write!(formatter, "no registered Native Provider implements {id}")
            }
            Self::AmbiguousProvider {
                requirement,
                candidates,
            } => write!(
                formatter,
                "Native requirement {requirement} is ambiguous between providers {candidates:?}"
            ),
            Self::ProviderNotRegistered(provider_id) => {
                write!(formatter, "Native Provider {provider_id} is not registered")
            }
            Self::DuplicateProviderImplementation(provider_id) => write!(
                formatter,
                "Native Provider {provider_id} already has a Rust service implementation"
            ),
            Self::ProviderImplementationNotRegistered(provider_id) => write!(
                formatter,
                "Native Provider {provider_id} has no Rust service implementation"
            ),
            Self::ProviderImplementationTypeMismatch(provider_id) => write!(
                formatter,
                "Native Provider {provider_id} service implementation has a different Rust type"
            ),
            Self::HostRegistryMismatch => formatter.write_str(
                "Native Provider service binding belongs to another Host Function registry",
            ),
            Self::HostSlotBoundToDifferentProvider {
                provider_id,
                existing_provider_id,
            } => write!(
                formatter,
                "Host Function slot already belongs to Native Provider {existing_provider_id}; {provider_id} cannot claim it"
            ),
            Self::HostRegistration(error) => write!(
                formatter,
                "Native Provider Host Function registration failed: {error:?}"
            ),
            Self::EmptyServiceBinding {
                provider_id,
                requirement,
            } => write!(
                formatter,
                "provider {provider_id} has no Host Function slots bound for {requirement}"
            ),
            Self::DuplicateServiceBinding {
                provider_id,
                requirement,
            } => write!(
                formatter,
                "provider {provider_id} already has a Host Function binding for {requirement}"
            ),
            Self::DuplicateServiceSlot {
                provider_id,
                requirement,
            } => write!(
                formatter,
                "provider {provider_id} repeats a Host Function slot for {requirement}"
            ),
            Self::ServiceNotBound {
                provider_id,
                requirement,
            } => write!(
                formatter,
                "provider {provider_id} has no Host Function binding for {requirement}"
            ),
            Self::UnknownSelectedProvider {
                requirement,
                provider_id,
            } => write!(
                formatter,
                "selected provider {provider_id} for {requirement} is not registered"
            ),
            Self::ProviderDoesNotProvide {
                requirement,
                provider_id,
            } => write!(
                formatter,
                "selected provider {provider_id} does not implement {requirement}"
            ),
            Self::AbiMismatch {
                provider_id,
                actual_major,
                actual_minor,
            } => write!(
                formatter,
                "provider {provider_id} does not support Runtime ABI {actual_major}.{actual_minor}"
            ),
            Self::TargetMismatch {
                provider_id,
                target,
            } => write!(
                formatter,
                "provider {provider_id} does not support target {target}"
            ),
            Self::CargoPackageUnavailable {
                provider_id,
                package_id,
            } => write!(
                formatter,
                "provider {provider_id} Cargo package {package_id:?} is absent from the target-resolved Cargo graph"
            ),
            Self::CargoPackageNotLinked {
                provider_id,
                package_id,
            } => write!(
                formatter,
                "provider {provider_id} Cargo package {package_id:?} is not reachable from the selected host dependency roots"
            ),
            Self::CargoTargetUnavailable {
                provider_id,
                target_name,
            } => write!(
                formatter,
                "provider {provider_id} Cargo library target {target_name:?} is absent or not statically linkable"
            ),
            Self::CargoFeaturesUnavailable {
                provider_id,
                missing,
            } => write!(
                formatter,
                "provider {provider_id} is missing Cargo features {missing:?}"
            ),
            Self::DuplicateProviderArtifact {
                provider_id,
                existing_provider_id,
                package_id,
                target_name,
            } => write!(
                formatter,
                "Native Providers {existing_provider_id} and {provider_id} both select Cargo library target {target_name} from {package_id}; declare one Provider that implements the shared services"
            ),
            Self::DependencyCycle(cycle) => write!(
                formatter,
                "Native Provider requirement cycle: {}",
                cycle.join(" -> ")
            ),
            Self::SelectionForUnrequestedRequirement(id) => write!(
                formatter,
                "provider selection was supplied for unrequested requirement {id}"
            ),
            Self::ClosureTooLarge => formatter
                .write_str("Native Provider closure exceeds the configured requirement limit"),
            Self::DependencyDepthExceeded => formatter.write_str(
                "Native Provider transitive requirement depth exceeds the supported limit",
            ),
        }
    }
}

impl std::error::Error for NativeProviderError {}

fn validate_provider_compatibility(
    provider: &NativeProviderDescriptorV1,
    runtime_abi: OgmaAbiVersion,
    cargo: &CargoResolvedGraph,
) -> Result<(), NativeProviderError> {
    if provider.abi_major != runtime_abi.major
        || runtime_abi.minor < provider.minimum_abi_minor
        || runtime_abi.minor > provider.maximum_abi_minor
    {
        return Err(NativeProviderError::AbiMismatch {
            provider_id: provider.provider_id.clone(),
            actual_major: runtime_abi.major,
            actual_minor: runtime_abi.minor,
        });
    }
    if !provider.supported_targets.contains(&cargo.target_triple) {
        return Err(NativeProviderError::TargetMismatch {
            provider_id: provider.provider_id.clone(),
            target: cargo.target_triple.clone(),
        });
    }
    let package = cargo
        .packages
        .get(&provider.cargo_package_id)
        .ok_or_else(|| NativeProviderError::CargoPackageUnavailable {
            provider_id: provider.provider_id.clone(),
            package_id: provider.cargo_package_id.clone(),
        })?;
    if !cargo.package_is_linked_from_host(&provider.cargo_package_id) {
        return Err(NativeProviderError::CargoPackageNotLinked {
            provider_id: provider.provider_id.clone(),
            package_id: provider.cargo_package_id.clone(),
        });
    }
    if !package.targets.iter().any(|target| {
        target.name == provider.cargo_target_name
            && (target.crate_types.contains("lib") || target.crate_types.contains("staticlib"))
    }) {
        return Err(NativeProviderError::CargoTargetUnavailable {
            provider_id: provider.provider_id.clone(),
            target_name: provider.cargo_target_name.clone(),
        });
    }
    let missing = provider
        .required_cargo_features
        .difference(&package.enabled_features)
        .cloned()
        .collect::<Vec<_>>();
    if !missing.is_empty() {
        return Err(NativeProviderError::CargoFeaturesUnavailable {
            provider_id: provider.provider_id.clone(),
            missing,
        });
    }
    Ok(())
}

fn provider_plan_entry(
    provider: &NativeProviderDescriptorV1,
    cargo: &CargoResolvedGraph,
) -> Result<NativeProviderPlanEntry, NativeProviderError> {
    let package = cargo
        .packages
        .get(&provider.cargo_package_id)
        .ok_or_else(|| NativeProviderError::CargoPackageUnavailable {
            provider_id: provider.provider_id.clone(),
            package_id: provider.cargo_package_id.clone(),
        })?;
    let target = package
        .targets
        .iter()
        .find(|target| target.name == provider.cargo_target_name)
        .filter(|target| {
            target.crate_types.contains("lib") || target.crate_types.contains("staticlib")
        })
        .ok_or_else(|| NativeProviderError::CargoTargetUnavailable {
            provider_id: provider.provider_id.clone(),
            target_name: provider.cargo_target_name.clone(),
        })?;
    Ok(NativeProviderPlanEntry {
        provider_id: provider.provider_id.clone(),
        version: provider.version.clone(),
        abi_major: provider.abi_major,
        minimum_abi_minor: provider.minimum_abi_minor,
        maximum_abi_minor: provider.maximum_abi_minor,
        supported_targets: provider.supported_targets.clone(),
        provides: provider.provides.clone(),
        requires: provider.requires.clone(),
        required_cargo_features: provider.required_cargo_features.clone(),
        cargo: NativeProviderCargoProvenance {
            package_id: package.id.clone(),
            package_name: package.name.clone(),
            version: package.version.clone(),
            source: package.source.clone(),
            enabled_features: package.enabled_features.clone(),
        },
        cargo_target_name: target.name.clone(),
        artifact_crate_types: target.crate_types.clone(),
    })
}

fn preferred_compatibility_failure(
    requirement: &str,
    failures: Vec<NativeProviderError>,
) -> NativeProviderError {
    for variant in [
        "cargo_package_unavailable",
        "cargo_package_not_linked",
        "cargo_target_unavailable",
        "cargo_features_unavailable",
        "abi_mismatch",
        "target_mismatch",
    ] {
        if let Some(error) = failures.iter().find(|error| error.code() == variant) {
            return error.clone();
        }
    }
    NativeProviderError::MissingProvider(requirement.to_owned())
}

fn valid_native_requirement(value: &str) -> bool {
    let Some(service_path) = value.strip_prefix("native.") else {
        return false;
    };
    !service_path.is_empty()
        && service_path
            .split('.')
            .all(valid_native_requirement_segment)
}

fn valid_native_requirement_segment(value: &str) -> bool {
    let mut segments = value.split(['-', '_']);
    let Some(first) = segments.next() else {
        return false;
    };
    !first.is_empty()
        && first.as_bytes()[0].is_ascii_lowercase()
        && first
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        && segments.all(|segment| {
            !segment.is_empty()
                && segment
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        })
}

fn valid_provider_id(value: &str) -> bool {
    !value.is_empty()
        && value.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"._-".contains(&byte)
        })
        && value
            .split(['.', '-', '_'])
            .all(|part| !part.is_empty() && part.as_bytes()[0].is_ascii_lowercase())
}

fn valid_target(value: &str) -> bool {
    value.len() >= 3
        && value.len() <= 128
        && value.split('-').count() >= 2
        && value.split('-').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        })
}

fn valid_cargo_target_name(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

fn valid_cargo_feature(value: &str) -> bool {
    !value.is_empty()
        && !value.contains('\0')
        && !value.chars().any(char::is_whitespace)
        && !value.starts_with('/')
}

fn valid_semver(value: &str) -> bool {
    let mut build_parts = value.split('+');
    let without_build = build_parts.next().unwrap_or_default();
    let build = build_parts.next();
    if build_parts.next().is_some() {
        return false;
    }
    if let Some(build) = build
        && !valid_semver_identifiers(build, false)
    {
        return false;
    }

    let mut version_parts = without_build.splitn(2, '-');
    let core = version_parts.next().unwrap_or_default();
    let prerelease = version_parts.next();
    if let Some(prerelease) = prerelease
        && !valid_semver_identifiers(prerelease, true)
    {
        return false;
    }
    let numeric = core.split('.').collect::<Vec<_>>();
    numeric.len() == 3
        && numeric.iter().all(|part| {
            !part.is_empty()
                && part.bytes().all(|byte| byte.is_ascii_digit())
                && (*part == "0" || !part.starts_with('0'))
        })
}

fn valid_semver_identifiers(value: &str, reject_numeric_leading_zero: bool) -> bool {
    !value.is_empty()
        && value.split('.').all(|identifier| {
            !identifier.is_empty()
                && identifier
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
                && (!reject_numeric_leading_zero
                    || !identifier.bytes().all(|byte| byte.is_ascii_digit())
                    || identifier == "0"
                    || !identifier.starts_with('0'))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    const TARGET: &str = "x86_64-unknown-linux-gnu";
    const ABI: OgmaAbiVersion = OgmaAbiVersion {
        major: 1,
        minor: 4,
        patch: 0,
        reserved: 0,
        struct_size: 24,
        reserved2: 0,
        features: 0,
    };

    fn package(id: &str, name: &str, features: &[&str]) -> CargoResolvedPackage {
        CargoResolvedPackage {
            id: id.to_owned(),
            name: name.to_owned(),
            version: "1.2.3".to_owned(),
            source: None,
            enabled_features: features.iter().map(|item| (*item).to_owned()).collect(),
            targets: vec![CargoProviderTarget {
                name: name.replace('-', "_"),
                crate_types: BTreeSet::from(["lib".to_owned()]),
            }],
            dependencies: BTreeSet::new(),
        }
    }

    fn descriptor(
        id: &str,
        provides: &[&str],
        requires: &[&str],
        package_id: &str,
        cargo_name: &str,
    ) -> NativeProviderDescriptorV1 {
        NativeProviderDescriptorV1::new(
            id,
            "1.0.0",
            1,
            3,
            5,
            BTreeSet::from([TARGET.to_owned()]),
            provides.iter().map(|item| (*item).to_owned()).collect(),
            requires.iter().map(|item| (*item).to_owned()).collect(),
            package_id,
            cargo_name,
            BTreeSet::new(),
        )
    }

    fn cargo_graph(packages: Vec<CargoResolvedPackage>) -> CargoResolvedGraph {
        let roots = packages.iter().map(|package| package.id.clone()).collect();
        CargoResolvedGraph::new(TARGET, roots, packages).unwrap()
    }

    #[test]
    fn descriptor_validation_rejects_wrong_namespace_and_invalid_contract() {
        let mut invalid = descriptor(
            "ogma.crypto.rust",
            &["crypto.digest"],
            &[],
            "path+file:///host#crypto-provider@1.2.3",
            "crypto_provider",
        );
        assert_eq!(invalid.validate().unwrap_err().code(), "invalid_descriptor");
        invalid.provides = BTreeSet::from(["native.crypto.digest".to_owned()]);
        invalid.maximum_abi_minor = 2;
        assert_eq!(invalid.validate().unwrap_err().code(), "invalid_descriptor");
        for malformed in [
            "native.",
            "native..crypto",
            "native.crypto.",
            "native.crypto..digest",
            "native.Crypto.digest",
            "native.crypto/../digest",
        ] {
            assert!(
                !valid_native_requirement(malformed),
                "malformed Native requirement {malformed:?} must be rejected"
            );
        }
        assert!(valid_native_requirement("native.crypto.digest"));
        assert!(valid_native_requirement("native.entropy-source.v2"));
        assert!(valid_native_requirement("native.storage_key.read"));
        assert!(!valid_semver("1.0.0-alpha.01"));
        assert!(!valid_semver("1.0.0-alpha..beta"));
        assert!(valid_semver("1.0.0-rc.1+build.7"));
    }

    #[test]
    fn cargo_graph_accepts_current_cargo_path_ids_and_rejects_malformed_ids() {
        let current_cargo_package_id = "path+file:///workspace/crates/crypto-provider#1.2.3";
        let package = CargoResolvedPackage {
            id: current_cargo_package_id.to_owned(),
            name: "crypto-provider".to_owned(),
            version: "1.2.3".to_owned(),
            source: None,
            enabled_features: BTreeSet::new(),
            targets: vec![CargoProviderTarget {
                name: "crypto_provider".to_owned(),
                crate_types: BTreeSet::from(["lib".to_owned()]),
            }],
            dependencies: BTreeSet::new(),
        };
        assert!(
            CargoResolvedGraph::new(
                TARGET,
                BTreeSet::from([current_cargo_package_id.to_owned()]),
                vec![package],
            )
            .is_ok()
        );

        let malformed = CargoResolvedPackage {
            id: "malformed package id".to_owned(),
            name: "crypto-provider".to_owned(),
            version: "1.2.3".to_owned(),
            source: None,
            enabled_features: BTreeSet::new(),
            targets: vec![CargoProviderTarget {
                name: "crypto_provider".to_owned(),
                crate_types: BTreeSet::from(["lib".to_owned()]),
            }],
            dependencies: BTreeSet::new(),
        };
        assert_eq!(
            CargoResolvedGraph::new(
                TARGET,
                BTreeSet::from([malformed.id.clone()]),
                vec![malformed],
            )
            .unwrap_err()
            .code(),
            "invalid_cargo_graph"
        );
    }

    #[test]
    fn registration_rejects_duplicate_provider_identity() {
        let mut registry = NativeProviderRegistry::default();
        let provider = descriptor(
            "ogma.crypto.rust",
            &["native.crypto.digest"],
            &[],
            "path+file:///host#crypto-provider@1.2.3",
            "crypto_provider",
        );
        registry.register(provider.clone()).unwrap();
        assert_eq!(
            registry.register(provider).unwrap_err().code(),
            "duplicate_provider_id"
        );
    }

    #[test]
    fn resolves_transitive_requirements_and_deduplicates_multi_service_provider() {
        let mut registry = NativeProviderRegistry::default();
        registry
            .register(descriptor(
                "ogma.crypto.rust",
                &["native.crypto.digest", "native.crypto.random"],
                &["native.entropy.source"],
                "path+file:///host#crypto-provider@1.2.3",
                "crypto_provider",
            ))
            .unwrap();
        registry
            .register(descriptor(
                "ogma.entropy.system",
                &["native.entropy.source"],
                &[],
                "path+file:///host#entropy-provider@1.0.0",
                "entropy_provider",
            ))
            .unwrap();
        let cargo = cargo_graph(vec![
            package(
                "path+file:///host#crypto-provider@1.2.3",
                "crypto-provider",
                &[],
            ),
            package(
                "path+file:///host#entropy-provider@1.0.0",
                "entropy-provider",
                &[],
            ),
        ]);
        let plan = registry
            .resolve(
                &BTreeSet::from([
                    "native.crypto.digest".to_owned(),
                    "native.crypto.random".to_owned(),
                ]),
                &BTreeMap::new(),
                ABI,
                &cargo,
            )
            .unwrap();
        assert_eq!(plan.providers().len(), 2);
        assert_eq!(plan.mappings().len(), 3);
        assert_eq!(
            plan.root_requirements(),
            &[
                "native.crypto.digest".to_owned(),
                "native.crypto.random".to_owned()
            ]
        );
        assert_eq!(
            plan.mappings()
                .iter()
                .map(|item| (item.requirement_id.as_str(), item.provider_id.as_str()))
                .collect::<Vec<_>>(),
            vec![
                ("native.crypto.digest", "ogma.crypto.rust"),
                ("native.crypto.random", "ogma.crypto.rust"),
                ("native.entropy.source", "ogma.entropy.system"),
            ]
        );
    }

    #[test]
    fn ambiguous_provider_requires_explicit_deterministic_selection() {
        let mut registry = NativeProviderRegistry::default();
        registry
            .register(descriptor(
                "ogma.crypto.primary",
                &["native.crypto.digest"],
                &[],
                "path+file:///host#crypto-primary@1.0.0",
                "crypto_primary",
            ))
            .unwrap();
        registry
            .register(descriptor(
                "ogma.crypto.secondary",
                &["native.crypto.digest"],
                &[],
                "path+file:///host#crypto-secondary@1.0.0",
                "crypto_secondary",
            ))
            .unwrap();
        let cargo = cargo_graph(vec![
            package(
                "path+file:///host#crypto-primary@1.0.0",
                "crypto-primary",
                &[],
            ),
            package(
                "path+file:///host#crypto-secondary@1.0.0",
                "crypto-secondary",
                &[],
            ),
        ]);
        let requirements = BTreeSet::from(["native.crypto.digest".to_owned()]);
        let error = registry
            .resolve(&requirements, &BTreeMap::new(), ABI, &cargo)
            .unwrap_err();
        assert_eq!(error.code(), "ambiguous_provider");
        let selection = BTreeMap::from([(
            "native.crypto.digest".to_owned(),
            "ogma.crypto.secondary".to_owned(),
        )]);
        let plan = registry
            .resolve(&requirements, &selection, ABI, &cargo)
            .unwrap();
        assert_eq!(plan.mappings()[0].provider_id, "ogma.crypto.secondary");

        registry
            .register(descriptor(
                "ogma.crypto.wrapper",
                &["native.crypto.wrapper"],
                &["native.crypto.digest"],
                "path+file:///host#crypto-wrapper@1.0.0",
                "crypto_wrapper",
            ))
            .unwrap();
        let transitive_cargo = cargo_graph(vec![
            package(
                "path+file:///host#crypto-primary@1.0.0",
                "crypto-primary",
                &[],
            ),
            package(
                "path+file:///host#crypto-secondary@1.0.0",
                "crypto-secondary",
                &[],
            ),
            package(
                "path+file:///host#crypto-wrapper@1.0.0",
                "crypto-wrapper",
                &[],
            ),
        ]);
        let transitive_roots = BTreeSet::from(["native.crypto.wrapper".to_owned()]);
        let transitive_selection = BTreeMap::from([(
            "native.crypto.digest".to_owned(),
            "ogma.crypto.secondary".to_owned(),
        )]);
        let transitive_plan = registry
            .resolve(
                &transitive_roots,
                &transitive_selection,
                ABI,
                &transitive_cargo,
            )
            .unwrap();
        assert_eq!(transitive_plan.mappings().len(), 2);
        assert_eq!(
            transitive_plan
                .mappings()
                .iter()
                .find(|mapping| mapping.requirement_id == "native.crypto.digest")
                .unwrap()
                .provider_id,
            "ogma.crypto.secondary"
        );
        let unused_selection = BTreeMap::from([
            (
                "native.crypto.digest".to_owned(),
                "ogma.crypto.secondary".to_owned(),
            ),
            (
                "native.crypto.unused".to_owned(),
                "ogma.crypto.secondary".to_owned(),
            ),
        ]);
        assert_eq!(
            registry
                .resolve(&requirements, &unused_selection, ABI, &cargo)
                .unwrap_err()
                .code(),
            "selection_for_unrequested_requirement"
        );
    }

    #[test]
    fn missing_abi_target_cargo_package_and_features_fail_closed() {
        let mut registry = NativeProviderRegistry::default();
        let mut provider = descriptor(
            "ogma.crypto.rust",
            &["native.crypto.digest"],
            &[],
            "path+file:///host#crypto-provider@1.2.3",
            "crypto_provider",
        );
        provider.required_cargo_features = BTreeSet::from(["digest".to_owned()]);
        registry.register(provider.clone()).unwrap();
        let requirements = BTreeSet::from(["native.crypto.digest".to_owned()]);
        let cargo = cargo_graph(vec![package(
            "path+file:///host#crypto-provider@1.2.3",
            "crypto-provider",
            &[],
        )]);
        assert_eq!(
            registry
                .resolve(&requirements, &BTreeMap::new(), ABI, &cargo)
                .unwrap_err()
                .code(),
            "cargo_features_unavailable"
        );
        let enabled = cargo_graph(vec![package(
            "path+file:///host#crypto-provider@1.2.3",
            "crypto-provider",
            &["digest"],
        )]);
        let old_abi = OgmaAbiVersion { minor: 2, ..ABI };
        assert_eq!(
            registry
                .resolve(&requirements, &BTreeMap::new(), old_abi, &enabled)
                .unwrap_err()
                .code(),
            "abi_mismatch"
        );
        let wrong_target = CargoResolvedGraph::new(
            "aarch64-unknown-linux-gnu",
            BTreeSet::from(["path+file:///host#crypto-provider@1.2.3".to_owned()]),
            vec![package(
                "path+file:///host#crypto-provider@1.2.3",
                "crypto-provider",
                &["digest"],
            )],
        )
        .unwrap();
        assert_eq!(
            registry
                .resolve(&requirements, &BTreeMap::new(), ABI, &wrong_target)
                .unwrap_err()
                .code(),
            "target_mismatch"
        );
        let absent = cargo_graph(vec![package(
            "path+file:///host#host-app@1.0.0",
            "host-app",
            &[],
        )]);
        assert_eq!(
            registry
                .resolve(&requirements, &BTreeMap::new(), ABI, &absent)
                .unwrap_err()
                .code(),
            "cargo_package_unavailable"
        );
    }

    #[test]
    fn cargo_package_present_only_as_non_linked_dependency_is_rejected() {
        let mut registry = NativeProviderRegistry::default();
        registry
            .register(descriptor(
                "ogma.crypto.rust",
                &["native.crypto.digest"],
                &[],
                "path+file:///host#crypto-provider@1.2.3",
                "crypto_provider",
            ))
            .unwrap();
        let host_id = "path+file:///host#host-app@1.0.0";
        let provider_id = "path+file:///host#crypto-provider@1.2.3";
        let cargo = CargoResolvedGraph::new(
            TARGET,
            BTreeSet::from([host_id.to_owned()]),
            vec![
                package(host_id, "host-app", &[]),
                package(provider_id, "crypto-provider", &[]),
            ],
        )
        .unwrap();
        let error = registry
            .resolve(
                &BTreeSet::from(["native.crypto.digest".to_owned()]),
                &BTreeMap::new(),
                ABI,
                &cargo,
            )
            .unwrap_err();
        assert_eq!(error.code(), "cargo_package_not_linked");
    }

    #[test]
    fn distinct_provider_ids_cannot_duplicate_one_compiled_cargo_library_target() {
        let package_id = "path+file:///host#crypto-provider@1.2.3";
        let mut registry = NativeProviderRegistry::default();
        registry
            .register(descriptor(
                "ogma.crypto.digest",
                &["native.crypto.digest"],
                &[],
                package_id,
                "crypto_provider",
            ))
            .unwrap();
        registry
            .register(descriptor(
                "ogma.crypto.random",
                &["native.crypto.random"],
                &[],
                package_id,
                "crypto_provider",
            ))
            .unwrap();
        let cargo = cargo_graph(vec![package(package_id, "crypto-provider", &[])]);
        assert_eq!(
            registry
                .resolve(
                    &BTreeSet::from([
                        "native.crypto.digest".to_owned(),
                        "native.crypto.random".to_owned(),
                    ]),
                    &BTreeMap::new(),
                    ABI,
                    &cargo,
                )
                .unwrap_err()
                .code(),
            "duplicate_provider_artifact"
        );
    }

    #[test]
    fn provider_dependency_cycles_and_invalid_selections_fail_closed() {
        let mut registry = NativeProviderRegistry::default();
        registry
            .register(descriptor(
                "ogma.provider.a",
                &["native.a"],
                &["native.b"],
                "path+file:///host#provider-a@1.0.0",
                "provider_a",
            ))
            .unwrap();
        registry
            .register(descriptor(
                "ogma.provider.b",
                &["native.b"],
                &["native.a"],
                "path+file:///host#provider-b@1.0.0",
                "provider_b",
            ))
            .unwrap();
        let cargo = cargo_graph(vec![
            package("path+file:///host#provider-a@1.0.0", "provider-a", &[]),
            package("path+file:///host#provider-b@1.0.0", "provider-b", &[]),
        ]);
        let requirements = BTreeSet::from(["native.a".to_owned()]);
        assert_eq!(
            registry
                .resolve(&requirements, &BTreeMap::new(), ABI, &cargo)
                .unwrap_err()
                .code(),
            "dependency_cycle"
        );
    }

    #[test]
    fn provider_service_bindings_reuse_host_slots_and_follow_host_lifecycle() {
        let engine = crate::Engine::new(crate::EngineConfig::default()).unwrap();
        let mut runtime = engine.create_runtime().unwrap();
        let context = runtime.create_context().unwrap();
        let implementation = Rc::new(());
        let callback_implementation = implementation.clone();
        let slot = context
            .register_host_function(
                crate::HostFunctionDescriptor::new(0x7701, "native.test.shared")
                    .requiring_capabilities(0b10),
                move |_, _| {
                    let _shared_service = &callback_implementation;
                    Ok(crate::HostCallCompletion::Normal(crate::Value::undefined()))
                },
            )
            .unwrap();
        let host_registry = context.host_function_registry();

        let mut registry = NativeProviderRegistry::default();
        let provider = descriptor(
            "ogma.test.shared",
            &["native.shared", "native.shared.alias"],
            &[],
            "path+file:///host#shared-provider@1.0.0",
            "shared_provider",
        );
        registry.register(provider.clone()).unwrap();
        assert_eq!(
            registry
                .bind_service(
                    &host_registry,
                    "ogma.test.shared",
                    "native.shared",
                    vec![slot]
                )
                .unwrap_err()
                .code(),
            "provider_implementation_not_registered"
        );
        registry
            .register_provider_implementation("ogma.test.shared", implementation.clone())
            .unwrap();
        assert_eq!(
            registry
                .register_provider_implementation("ogma.test.shared", Rc::new(()))
                .unwrap_err()
                .code(),
            "duplicate_provider_implementation"
        );
        let direct_implementation = registry
            .provider_implementation::<()>("ogma.test.shared")
            .unwrap();
        assert!(Rc::ptr_eq(&implementation, &direct_implementation));
        assert_eq!(
            registry
                .provider_implementation::<String>("ogma.test.shared")
                .unwrap_err()
                .code(),
            "provider_implementation_type_mismatch"
        );
        assert_eq!(
            registry
                .bind_service(
                    &host_registry,
                    "ogma.test.shared",
                    "native.shared",
                    vec![slot, slot],
                )
                .unwrap_err()
                .code(),
            "duplicate_service_slot"
        );
        registry
            .bind_service(
                &host_registry,
                "ogma.test.shared",
                "native.shared",
                vec![slot],
            )
            .unwrap();
        assert_eq!(
            registry
                .bind_service(
                    &host_registry,
                    "ogma.test.shared",
                    "native.shared",
                    vec![slot]
                )
                .unwrap_err()
                .code(),
            "duplicate_service_binding"
        );
        registry
            .bind_service(
                &host_registry,
                "ogma.test.shared",
                "native.shared.alias",
                vec![slot],
            )
            .unwrap();
        registry
            .register(descriptor(
                "ogma.test.other",
                &["native.shared"],
                &[],
                "path+file:///host#other-provider@1.0.0",
                "other_provider",
            ))
            .unwrap();
        registry
            .register_provider_implementation("ogma.test.other", Rc::new(()))
            .unwrap();
        assert_eq!(
            registry
                .bind_service(
                    &host_registry,
                    "ogma.test.other",
                    "native.shared",
                    vec![slot],
                )
                .unwrap_err()
                .code(),
            "host_slot_bound_to_different_provider"
        );

        let other_engine = crate::Engine::new(crate::EngineConfig::default()).unwrap();
        let mut other_runtime = other_engine.create_runtime().unwrap();
        let other_context = other_runtime.create_context().unwrap();
        let other_registry = other_context.host_function_registry();
        assert_eq!(
            registry
                .service_slots(&other_registry, "ogma.test.shared", "native.shared")
                .unwrap_err()
                .code(),
            "host_registry_mismatch"
        );

        // Two independent API surfaces resolve the same existing Host Function slot.
        let first_surface = registry
            .service_slots(&host_registry, "ogma.test.shared", "native.shared")
            .unwrap();
        let second_surface = registry
            .service_slots(&host_registry, "ogma.test.shared", "native.shared.alias")
            .unwrap();
        assert_eq!(first_surface, &[slot]);
        assert_eq!(second_surface, &[slot]);

        let released_slots = registry.unregister_provider("ogma.test.shared").unwrap();
        assert_eq!(released_slots, vec![slot]);
        context.unregister_host_function(slot).unwrap();
        drop(direct_implementation);
        drop(implementation);

        // A stale generation cannot be rebound after the Host Function was unregistered.
        registry.register(provider).unwrap();
        registry
            .register_provider_implementation("ogma.test.shared", Rc::new(()))
            .unwrap();
        assert_eq!(
            registry
                .bind_service(
                    &host_registry,
                    "ogma.test.shared",
                    "native.shared",
                    vec![slot]
                )
                .unwrap_err()
                .code(),
            "host_registration_error"
        );
    }

    #[test]
    fn provider_plan_carries_exact_cargo_provenance_and_static_artifact_target() {
        let mut registry = NativeProviderRegistry::default();
        registry
            .register(descriptor(
                "ogma.crypto.rust",
                &["native.crypto.digest"],
                &[],
                "registry+https://github.com/rust-lang/crates.io-index#crypto-provider@1.2.3",
                "crypto_provider",
            ))
            .unwrap();
        let cargo = cargo_graph(vec![CargoResolvedPackage {
            id: "registry+https://github.com/rust-lang/crates.io-index#crypto-provider@1.2.3"
                .to_owned(),
            name: "crypto-provider".to_owned(),
            version: "1.2.3".to_owned(),
            source: Some("registry+https://github.com/rust-lang/crates.io-index".to_owned()),
            enabled_features: BTreeSet::new(),
            targets: vec![CargoProviderTarget {
                name: "crypto_provider".to_owned(),
                crate_types: BTreeSet::from(["lib".to_owned()]),
            }],
            dependencies: BTreeSet::new(),
        }]);
        let plan = registry
            .resolve(
                &BTreeSet::from(["native.crypto.digest".to_owned()]),
                &BTreeMap::new(),
                ABI,
                &cargo,
            )
            .unwrap();
        let provider = &plan.providers()[0];
        assert_eq!(provider.cargo.package_name, "crypto-provider");
        assert_eq!(provider.cargo.version, "1.2.3");
        assert_eq!(
            provider.cargo.source.as_deref(),
            Some("registry+https://github.com/rust-lang/crates.io-index")
        );
        assert_eq!(provider.cargo_target_name, "crypto_provider");
        assert_eq!(
            provider.artifact_crate_types,
            BTreeSet::from(["lib".to_owned()])
        );
    }
}
