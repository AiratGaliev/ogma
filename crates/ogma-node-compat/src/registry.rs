use crate::error::NodeCompatError;
use std::collections::HashMap;

/// Node.js reference documentation and upstream behaviour baseline.
pub const NODE_REFERENCE_VERSION: &str = "26.13.0";
/// Ogma package/Node compatibility profile revision.
pub const NODE_PROFILE_VERSION: &str = "1.1.0";

/// Owner of one Node builtin export implementation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BuiltinOwner {
    /// Implemented by the Node package resolver / module registry.
    Resolver,
    /// Implemented by the separate Node Base API layer.
    NodeBase,
    /// Implemented by a capability-backed Node Host adapter.
    NodeHost,
}

/// Evidence-backed implementation state published for a builtin export.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ImplementationStatus {
    /// Implemented and passed the declared tests for this exact surface.
    Supported,
    /// Only the explicitly listed subset is implemented and tested.
    Partial,
    /// Accepted for a later milestone, but not implemented or verified.
    Deferred,
    /// Deliberately excluded from this compatibility profile.
    Unsupported,
}

/// Whether an implementation is actually registered in the current build.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AdapterAvailability {
    /// The owning layer has a callable implementation in this build.
    Available,
    /// The owning layer is planned but is not implemented in this build.
    Deferred,
    /// The adapter exists in source, but the selected host did not register it.
    NotRegistered,
}

/// A host permission name; it is not a native provider or Cargo package ID.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct CapabilityRequirement(String);

impl CapabilityRequirement {
    /// Creates a capability identifier after validating its namespace.
    pub fn new(value: impl Into<String>) -> Result<Self, NodeCompatError> {
        let value = value.into();
        if value.is_empty()
            || value.starts_with("native.")
            || value.contains('\0')
            || value.chars().any(char::is_whitespace)
        {
            return Err(NodeCompatError::new(
                "ERR_OGMA_INVALID_CAPABILITY",
                "capability IDs must be non-empty permission names outside the native.* namespace",
            ));
        }
        Ok(Self(value))
    }

    /// Returns the stable permission identifier.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A logical Rust/native service requirement, not a package or provider name.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct NativeRequirementId(String);

impl NativeRequirementId {
    /// Creates a logical native-service identifier in the reserved native.* namespace.
    pub fn new(value: impl Into<String>) -> Result<Self, NodeCompatError> {
        let value = value.into();
        if !value.starts_with("native.")
            || value.len() <= "native.".len()
            || value.contains('\0')
            || value.chars().any(char::is_whitespace)
        {
            return Err(NodeCompatError::new(
                "ERR_OGMA_INVALID_NATIVE_REQUIREMENT",
                "native requirement IDs must use the non-empty native.* namespace",
            ));
        }
        Ok(Self(value))
    }

    /// Returns the stable logical service identifier.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Versioned metadata for one exported builtin symbol.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BuiltinExportMetadata {
    /// Ogma compatibility profile revision that defines this symbol metadata.
    pub profile_version: &'static str,
    /// Node.js reference release for the symbol contract.
    pub node_reference_version: &'static str,
    /// Exact public export name.
    pub export: String,
    /// Owning compatibility layer.
    pub owner: BuiltinOwner,
    /// Required host permission, if any.
    pub required_capability: Option<CapabilityRequirement>,
    /// Logical native service consumed by this export, if any.
    pub native_requirement: Option<NativeRequirementId>,
    /// Declared implementation state for this exact export.
    pub status: ImplementationStatus,
    /// Availability in the selected build/host.
    pub availability: AdapterAvailability,
}

impl BuiltinExportMetadata {
    /// Creates and validates one builtin export record.
    pub fn new(
        export: impl Into<String>,
        owner: BuiltinOwner,
        required_capability: Option<CapabilityRequirement>,
        native_requirement: Option<NativeRequirementId>,
        status: ImplementationStatus,
        availability: AdapterAvailability,
    ) -> Result<Self, NodeCompatError> {
        let export = export.into();
        if export.is_empty()
            || export.contains('/')
            || export.contains('\0')
            || export.chars().any(char::is_whitespace)
        {
            return Err(NodeCompatError::new(
                "ERR_OGMA_INVALID_BUILTIN_METADATA",
                "builtin export name is invalid",
            ));
        }
        if matches!(
            status,
            ImplementationStatus::Supported | ImplementationStatus::Partial
        ) && availability != AdapterAvailability::Available
        {
            return Err(NodeCompatError::new(
                "ERR_OGMA_INVALID_BUILTIN_METADATA",
                "a builtin export cannot be supported or partial without an available adapter",
            ));
        }
        Ok(Self {
            profile_version: NODE_PROFILE_VERSION,
            node_reference_version: NODE_REFERENCE_VERSION,
            export,
            owner,
            required_capability,
            native_requirement,
            status,
            availability,
        })
    }
}

/// Registered identity and selected export metadata for one Node builtin.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BuiltinModuleDescriptor {
    /// Ogma compatibility profile revision that defines this module identity.
    pub profile_version: &'static str,
    /// Node.js reference release used for this module identity.
    pub node_reference_version: &'static str,
    /// Canonical Node-prefixed specifier, such as node:util.
    pub canonical_specifier: String,
    /// Accepted bare aliases, each sharing the canonical identity/cache entry.
    pub bare_aliases: Vec<String>,
    /// Metadata for explicitly selected exports; unlisted exports are unsupported.
    pub exports: Vec<BuiltinExportMetadata>,
}

/// Registry of builtin identities for one explicitly selected Node profile.
///
/// Registering a builtin never grants its declared capabilities.
pub struct BuiltinRegistry {
    modules: HashMap<String, BuiltinModuleDescriptor>,
    aliases: HashMap<String, String>,
    builtin_modules: Vec<String>,
}

impl BuiltinRegistry {
    /// Builds the initial narrow profile registry.
    ///
    /// node:module has a partial resolver-owned implementation. The selected
    /// node:util, node:tty and node:crypto symbols are metadata only and remain
    /// deferred until their owning M2/M4 adapters are implemented.
    pub fn initial() -> Self {
        let mut registry = Self {
            modules: HashMap::new(),
            aliases: HashMap::new(),
            builtin_modules: Vec::new(),
        };

        let mut module_exports = Vec::new();
        for export in ["createRequire", "isBuiltin", "builtinModules"] {
            module_exports.push(
                BuiltinExportMetadata::new(
                    export,
                    BuiltinOwner::Resolver,
                    None,
                    None,
                    ImplementationStatus::Partial,
                    AdapterAvailability::Available,
                )
                .expect("static builtin metadata is valid"),
            );
        }
        registry
            .register("node:module", &["module"], module_exports)
            .expect("static builtin metadata is valid");

        registry
            .register(
                "node:util",
                &["util"],
                ["formatWithOptions", "inspect", "deprecate"]
                    .into_iter()
                    .map(|export| {
                        BuiltinExportMetadata::new(
                            export,
                            BuiltinOwner::NodeBase,
                            if export == "deprecate" {
                                Some(
                                    CapabilityRequirement::new("process.stderr.write")
                                        .expect("static capability is valid"),
                                )
                            } else {
                                None
                            },
                            None,
                            ImplementationStatus::Deferred,
                            AdapterAvailability::Deferred,
                        )
                        .expect("static builtin metadata is valid")
                    })
                    .collect(),
            )
            .expect("static builtin metadata is valid");

        registry
            .register(
                "node:tty",
                &["tty"],
                vec![
                    BuiltinExportMetadata::new(
                        "isatty",
                        BuiltinOwner::NodeBase,
                        Some(
                            CapabilityRequirement::new("terminal.isatty")
                                .expect("static capability is valid"),
                        ),
                        None,
                        ImplementationStatus::Deferred,
                        AdapterAvailability::Deferred,
                    )
                    .expect("static builtin metadata is valid"),
                ],
            )
            .expect("static builtin metadata is valid");

        registry
            .register(
                "node:crypto",
                &["crypto"],
                vec![
                    BuiltinExportMetadata::new(
                        "createHash",
                        BuiltinOwner::NodeHost,
                        Some(
                            CapabilityRequirement::new("crypto.digest")
                                .expect("static capability is valid"),
                        ),
                        Some(
                            NativeRequirementId::new("native.crypto.digest")
                                .expect("static native requirement is valid"),
                        ),
                        ImplementationStatus::Deferred,
                        AdapterAvailability::Deferred,
                    )
                    .expect("static builtin metadata is valid"),
                    BuiltinExportMetadata::new(
                        "randomBytes",
                        BuiltinOwner::NodeHost,
                        Some(
                            CapabilityRequirement::new("crypto.random")
                                .expect("static capability is valid"),
                        ),
                        Some(
                            NativeRequirementId::new("native.crypto.random")
                                .expect("static native requirement is valid"),
                        ),
                        ImplementationStatus::Deferred,
                        AdapterAvailability::Deferred,
                    )
                    .expect("static builtin metadata is valid"),
                ],
            )
            .expect("static builtin metadata is valid");

        registry
    }

    /// Registers a canonical builtin and its aliases, rejecting duplicate identity.
    pub fn register(
        &mut self,
        canonical_specifier: &str,
        aliases: &[&str],
        exports: Vec<BuiltinExportMetadata>,
    ) -> Result<(), NodeCompatError> {
        let Some(builtin_name) = canonical_specifier.strip_prefix("node:") else {
            return Err(NodeCompatError::new(
                "ERR_OGMA_INVALID_BUILTIN_METADATA",
                format!("invalid builtin identity {canonical_specifier:?}"),
            ));
        };
        if builtin_name.is_empty()
            || builtin_name.split('/').any(|part| {
                part.is_empty() || part == "." || part == ".."
            })
            || canonical_specifier.contains('\0')
            || canonical_specifier.contains('\\')
            || canonical_specifier.contains('?')
            || canonical_specifier.contains('#')
            || canonical_specifier.chars().any(char::is_whitespace)
            || self.modules.contains_key(canonical_specifier)
        {
            return Err(NodeCompatError::new(
                "ERR_OGMA_INVALID_BUILTIN_METADATA",
                format!("invalid or duplicate builtin identity {canonical_specifier:?}"),
            ));
        }
        let mut unique_exports = HashMap::new();
        for export in &exports {
            if export.export.is_empty()
                || export.export.contains('/')
                || export.export.contains('\0')
                || export.export.chars().any(char::is_whitespace)
                || export.profile_version != NODE_PROFILE_VERSION
                || export.node_reference_version != NODE_REFERENCE_VERSION
                || (matches!(
                    export.status,
                    ImplementationStatus::Supported | ImplementationStatus::Partial
                ) && export.availability != AdapterAvailability::Available)
            {
                return Err(NodeCompatError::new(
                    "ERR_OGMA_INVALID_BUILTIN_METADATA",
                    format!(
                        "invalid, stale or unavailable export metadata for {} in {canonical_specifier}",
                        export.export
                    ),
                ));
            }
            if export.native_requirement.is_some() && export.owner != BuiltinOwner::NodeHost {
                return Err(NodeCompatError::new(
                    "ERR_OGMA_INVALID_BUILTIN_METADATA",
                    format!(
                        "native service requirement on non-host export {} in {canonical_specifier}",
                        export.export
                    ),
                ));
            }
            if unique_exports.insert(export.export.as_str(), ()).is_some() {
                return Err(NodeCompatError::new(
                    "ERR_OGMA_INVALID_BUILTIN_METADATA",
                    format!(
                        "duplicate export {} in {canonical_specifier}",
                        export.export
                    ),
                ));
            }
        }
        let mut unique_aliases = HashMap::new();
        let mut bare_aliases = Vec::new();
        for alias in aliases {
            if alias.is_empty()
                || *alias == "."
                || *alias == ".."
                || alias.starts_with("node:")
                || alias.contains('/')
                || alias.contains('\\')
                || alias.contains(':')
                || alias.contains('#')
                || alias.contains('\0')
                || alias.chars().any(char::is_whitespace)
                || self.aliases.contains_key(*alias)
                || unique_aliases.insert(*alias, ()).is_some()
            {
                return Err(NodeCompatError::new(
                    "ERR_OGMA_INVALID_BUILTIN_METADATA",
                    format!("invalid or duplicate builtin alias {alias:?}"),
                ));
            }
            bare_aliases.push((*alias).to_owned());
        }
        for alias in &bare_aliases {
            self.aliases
                .insert(alias.clone(), canonical_specifier.to_owned());
        }
        self.builtin_modules
            .push(canonical_specifier["node:".len()..].to_owned());
        self.modules.insert(
            canonical_specifier.to_owned(),
            BuiltinModuleDescriptor {
                profile_version: NODE_PROFILE_VERSION,
                node_reference_version: NODE_REFERENCE_VERSION,
                canonical_specifier: canonical_specifier.to_owned(),
                bare_aliases,
                exports,
            },
        );
        self.builtin_modules.sort();
        self.builtin_modules.dedup();
        Ok(())
    }

    /// Resolves a prefixed builtin or an explicitly registered bare alias.
    #[must_use]
    pub fn resolve(&self, specifier: &str) -> Option<&BuiltinModuleDescriptor> {
        let canonical = if specifier.starts_with("node:") {
            specifier
        } else {
            self.aliases.get(specifier).map(String::as_str)?
        };
        self.modules.get(canonical)
    }

    /// Returns true only for an identity or alias in this selected registry.
    #[must_use]
    pub fn is_builtin(&self, specifier: &str) -> bool {
        self.resolve(specifier).is_some()
    }

    /// Returns the canonical identity for a registered builtin or alias.
    #[must_use]
    pub fn canonical_identity(&self, specifier: &str) -> Option<&str> {
        self.resolve(specifier)
            .map(|module| module.canonical_specifier.as_str())
    }

    /// Returns the descriptor for a canonical builtin identity.
    #[must_use]
    pub fn module(&self, canonical_specifier: &str) -> Option<&BuiltinModuleDescriptor> {
        self.modules.get(canonical_specifier)
    }

    /// Returns the selected builtin modules without exposing mutable storage.
    #[must_use]
    pub fn builtin_modules(&self) -> &[String] {
        &self.builtin_modules
    }

    /// Iterates over builtin modules in deterministic canonical order.
    pub fn modules(&self) -> impl Iterator<Item = &BuiltinModuleDescriptor> {
        let mut modules: Vec<_> = self.modules.values().collect();
        modules.sort_by(|left, right| left.canonical_specifier.cmp(&right.canonical_specifier));
        modules.into_iter()
    }
}

impl Default for BuiltinRegistry {
    fn default() -> Self {
        Self::initial()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aliases_share_the_canonical_builtin_identity() {
        let registry = BuiltinRegistry::initial();
        assert_eq!(registry.canonical_identity("util"), Some("node:util"));
        assert_eq!(registry.canonical_identity("node:util"), Some("node:util"));
        assert_eq!(registry.canonical_identity("tty"), Some("node:tty"));
        assert_eq!(registry.canonical_identity("node:tty"), Some("node:tty"));
    }

    #[test]
    fn node_module_exports_and_builtin_list_match_the_initial_profile_subset() {
        let registry = BuiltinRegistry::initial();
        let module = registry.module("node:module").expect("module descriptor");
        assert_eq!(module.profile_version, NODE_PROFILE_VERSION);
        assert_eq!(module.node_reference_version, NODE_REFERENCE_VERSION);
        assert_eq!(module.bare_aliases, vec!["module"]);
        assert_eq!(
            module
                .exports
                .iter()
                .map(|item| item.export.as_str())
                .collect::<Vec<_>>(),
            vec!["createRequire", "isBuiltin", "builtinModules"]
        );
        assert!(module.exports.iter().all(|item| {
            item.owner == BuiltinOwner::Resolver
                && item.required_capability.is_none()
                && item.native_requirement.is_none()
                && item.status == ImplementationStatus::Partial
                && item.availability == AdapterAvailability::Available
        }));
        assert!(registry.is_builtin("module"));
        assert!(registry.is_builtin("node:module"));
        assert!(!registry.is_builtin("node:fs"));
        assert_eq!(
            registry.builtin_modules(),
            &["crypto", "module", "tty", "util"]
        );
    }

    #[test]
    fn native_requirements_and_capabilities_use_distinct_namespaces() {
        let registry = BuiltinRegistry::initial();
        let crypto = registry.module("node:crypto").expect("crypto descriptor");
        let digest = crypto
            .exports
            .iter()
            .find(|item| item.export == "createHash")
            .expect("createHash export");
        assert_eq!(digest.profile_version, NODE_PROFILE_VERSION);
        assert_eq!(digest.node_reference_version, NODE_REFERENCE_VERSION);
        assert_eq!(
            digest
                .required_capability
                .as_ref()
                .map(CapabilityRequirement::as_str),
            Some("crypto.digest")
        );
        assert_eq!(
            digest
                .native_requirement
                .as_ref()
                .map(NativeRequirementId::as_str),
            Some("native.crypto.digest")
        );
    }

    #[test]
    fn deferred_exports_are_not_reported_as_implemented() {
        let registry = BuiltinRegistry::initial();
        let util = registry.module("node:util").expect("util descriptor");
        assert!(util.exports.iter().all(|export| {
            export.status == ImplementationStatus::Deferred
                && export.availability == AdapterAvailability::Deferred
        }));
    }

    #[test]
    fn builtin_registration_rejects_ambiguous_identities_and_aliases() {
        for identity in [
            "node:",
            "node:/module",
            "node:module/",
            "node:module/../fs",
            "node:module\\loader",
            "node:bad name",
        ] {
            let mut registry = BuiltinRegistry::initial();
            let error = registry
                .register(identity, &[], vec![])
                .expect_err("invalid builtin identity");
            assert_eq!(error.code(), "ERR_OGMA_INVALID_BUILTIN_METADATA");
        }

        for (index, alias) in ["", ".", "..", "bad alias", "module/loader", "node:module"]
            .into_iter()
            .enumerate()
        {
            let mut registry = BuiltinRegistry::initial();
            let identity = format!("node:custom{index}");
            let error = registry
                .register(&identity, &[alias], vec![])
                .expect_err("invalid bare alias");
            assert_eq!(error.code(), "ERR_OGMA_INVALID_BUILTIN_METADATA");
        }

        let mut registry = BuiltinRegistry::initial();
        let duplicate_alias = registry
            .register("node:two-aliases", &["first", "first"], vec![])
            .expect_err("duplicate aliases within one descriptor");
        assert_eq!(
            duplicate_alias.code(),
            "ERR_OGMA_INVALID_BUILTIN_METADATA"
        );
    }

    #[test]
    fn builtin_registration_rejects_stale_profile_metadata() {
        let mut stale = BuiltinExportMetadata::new(
            "readFile",
            BuiltinOwner::NodeHost,
            None,
            None,
            ImplementationStatus::Deferred,
            AdapterAvailability::Deferred,
        )
        .expect("metadata");
        stale.profile_version = "0.0.0";
        let mut registry = BuiltinRegistry::initial();
        let error = registry
            .register("node:stale-profile", &[], vec![stale])
            .expect_err("stale profile metadata");
        assert_eq!(error.code(), "ERR_OGMA_INVALID_BUILTIN_METADATA");
    }

    #[test]
    fn native_requirements_are_only_allowed_on_node_host_exports() {
        let invalid_owner = BuiltinExportMetadata::new(
            "execute",
            BuiltinOwner::NodeBase,
            None,
            Some(
                NativeRequirementId::new("native.process.execute")
                    .expect("native requirement"),
            ),
            ImplementationStatus::Deferred,
            AdapterAvailability::Deferred,
        )
        .expect("metadata");
        let mut registry = BuiltinRegistry::initial();
        let error = registry
            .register("node:invalid-native-owner", &[], vec![invalid_owner])
            .expect_err("native requirement on a non-host export");
        assert_eq!(error.code(), "ERR_OGMA_INVALID_BUILTIN_METADATA");
    }

    #[test]
    fn supported_status_requires_an_available_adapter() {
        let result = BuiltinExportMetadata::new(
            "readFile",
            BuiltinOwner::NodeHost,
            None,
            None,
            ImplementationStatus::Supported,
            AdapterAvailability::Deferred,
        );
        assert_eq!(
            result
                .expect_err("deferred adapter cannot be called supported")
                .code(),
            "ERR_OGMA_INVALID_BUILTIN_METADATA"
        );
    }
}
