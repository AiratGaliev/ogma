use crate::commonjs::CommonJsModuleCache;
use crate::error::NodeCompatError;
use crate::package::{OrderedJson, PackageEntry, PackageGraph, PackageId, PackageType};
use crate::registry::BuiltinRegistry;
use std::path::{Component, Path, PathBuf};

/// Module loading mode used to select package conditional exports.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ResolutionMode {
    /// ECMAScript import resolution.
    Import,
    /// CommonJS require resolution.
    Require,
}

/// Runtime format selected for one resolved resource.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ModuleFormat {
    /// ECMAScript module.
    EcmaScript,
    /// CommonJS module.
    CommonJs,
    /// Registered Node builtin module.
    Builtin,
}

/// Canonical module identity used as a loader/cache key.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub enum ModuleIdentity {
    /// Canonical, absolute filesystem resource identity.
    File(PathBuf),
    /// Canonical builtin identity, always using the node: prefix.
    Builtin(String),
}

/// One result produced by the selected Node package-resolution profile.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResolvedNodeModule {
    /// Stable canonical identity for graph/cache reuse.
    pub(crate) identity: ModuleIdentity,
    /// Selected module format.
    pub(crate) format: ModuleFormat,
    /// Canonical filename for filesystem-backed modules.
    pub(crate) filename: Option<PathBuf>,
    /// Authorized package identity, absent for project entry files and builtins.
    pub(crate) package: Option<PackageId>,
}

impl ResolvedNodeModule {
    /// Returns the resolver-produced canonical identity for cache reuse.
    #[must_use]
    pub fn identity(&self) -> &ModuleIdentity {
        &self.identity
    }

    /// Returns the selected module format.
    #[must_use]
    pub const fn format(&self) -> ModuleFormat {
        self.format
    }

    /// Returns the canonical filename for filesystem-backed modules.
    #[must_use]
    pub fn filename(&self) -> Option<&Path> {
        self.filename.as_deref()
    }

    /// Returns the authorized package identity, if this is a package module.
    #[must_use]
    pub fn package(&self) -> Option<&PackageId> {
        self.package.as_ref()
    }
}

/// Explicit conditions and Node-profile selection for one resolver.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ResolverConfig {
    /// Whether the host selected the Node Compatibility Profile.
    pub node_profile: bool,
    /// Whether the profile's required Node adapters were registered by the host.
    pub node_adapters_registered: bool,
    /// Additional explicit package conditions: ogma, development or production.
    pub conditions: Vec<String>,
}

/// Node package resolver over one host-authorized pnpm isolated package graph.
pub struct NodePackageResolver {
    graph: PackageGraph,
    config: ResolverConfig,
    builtins: BuiltinRegistry,
}

impl NodePackageResolver {
    /// Creates a resolver after validating the selected conditions.
    pub fn new(graph: PackageGraph, config: ResolverConfig) -> Result<Self, NodeCompatError> {
        Self::with_registry(graph, config, BuiltinRegistry::initial())
    }

    /// Creates a resolver with an explicitly supplied builtin registry.
    pub fn with_registry(
        graph: PackageGraph,
        config: ResolverConfig,
        builtins: BuiltinRegistry,
    ) -> Result<Self, NodeCompatError> {
        let mut seen = std::collections::HashSet::new();
        for condition in &config.conditions {
            if !matches!(condition.as_str(), "ogma" | "development" | "production")
                || !seen.insert(condition.as_str())
            {
                return Err(NodeCompatError::new(
                    "ERR_OGMA_INVALID_CONDITION",
                    format!("invalid or duplicate configured condition {condition:?}"),
                ));
            }
        }
        if config.node_profile && !config.node_adapters_registered {
            return Err(NodeCompatError::new(
                "ERR_OGMA_INVALID_CONDITION",
                "the node condition requires the Node Compatibility Profile and registered Node adapters",
            ));
        }
        Ok(Self {
            graph,
            config,
            builtins,
        })
    }

    /// Resolves a specifier from an explicit importing file path.
    pub fn resolve(
        &self,
        referrer: impl AsRef<Path>,
        specifier: &str,
        mode: ResolutionMode,
    ) -> Result<ResolvedNodeModule, NodeCompatError> {
        validate_specifier(specifier)?;
        let referrer = self.graph.canonical_referrer(referrer.as_ref())?;
        self.resolve_from_canonical_referrer(&referrer, specifier, mode, 0)
    }

    /// Creates a require resolver permanently bound to an explicit absolute parent path.
    pub fn create_require<'a>(
        &'a self,
        parent: impl AsRef<Path>,
    ) -> Result<BoundRequire<'a>, NodeCompatError> {
        let parent = self.graph.canonical_require_parent(parent.as_ref())?;
        Ok(BoundRequire {
            resolver: self,
            parent,
        })
    }

    /// Creates a require resolver from an explicit absolute file URL.
    ///
    /// The URL is converted to a local path without granting filesystem access;
    /// the resulting parent is still checked against the host-authorized project
    /// root and package graph.
    pub fn create_require_from_file_url<'a>(
        &'a self,
        parent_url: &str,
    ) -> Result<BoundRequire<'a>, NodeCompatError> {
        self.create_require(file_url_to_path(parent_url)?)
    }

    /// Reports whether a specifier is a registered builtin in this selected profile.
    #[must_use]
    pub fn is_builtin(&self, specifier: &str) -> bool {
        self.builtins.is_builtin(specifier)
    }

    /// Returns the builtin module export metadata registry.
    #[must_use]
    pub fn builtins(&self) -> &BuiltinRegistry {
        &self.builtins
    }

    /// Returns the package graph used by this resolver.
    #[must_use]
    pub fn package_graph(&self) -> &PackageGraph {
        &self.graph
    }

    fn resolve_from_canonical_referrer(
        &self,
        referrer: &Path,
        specifier: &str,
        mode: ResolutionMode,
        depth: usize,
    ) -> Result<ResolvedNodeModule, NodeCompatError> {
        if depth > 16 {
            return Err(NodeCompatError::new(
                "ERR_PACKAGE_IMPORT_NOT_DEFINED",
                "package imports redirection exceeded the bounded resolution depth",
            ));
        }

        if let Some(builtin) = self.builtins.resolve(specifier) {
            return Ok(ResolvedNodeModule {
                identity: ModuleIdentity::Builtin(builtin.canonical_specifier.clone()),
                format: ModuleFormat::Builtin,
                filename: None,
                package: None,
            });
        }
        if specifier.starts_with("node:") {
            return Err(NodeCompatError::new(
                "ERR_UNKNOWN_BUILTIN_MODULE",
                format!("unknown builtin module {specifier:?}"),
            ));
        }

        let owner = self.graph.package_for_referrer(referrer);
        if specifier.starts_with('#') {
            return self.resolve_package_import(
                owner.ok_or_else(|| {
                    NodeCompatError::new(
                        "ERR_PACKAGE_IMPORT_NOT_DEFINED",
                        "package imports require a referrer inside an authorized package",
                    )
                })?,
                referrer,
                specifier,
                mode,
                depth + 1,
            );
        }

        if is_bare_specifier(specifier) {
            let (package_name, subpath) = split_package_specifier(specifier)?;
            if let Some(owner) = owner
                && owner.manifest.id.name == package_name
            {
                return self.resolve_package_entry(owner, &subpath, mode);
            }
            let package = self.graph.package_dependency(owner, &package_name)?;
            return self.resolve_package_entry(package, &subpath, mode);
        }

        self.resolve_relative(referrer, owner, specifier)
    }

    fn resolve_package_import(
        &self,
        owner: &PackageEntry,
        referrer: &Path,
        specifier: &str,
        mode: ResolutionMode,
        depth: usize,
    ) -> Result<ResolvedNodeModule, NodeCompatError> {
        let imports = owner.manifest.imports.as_ref().ok_or_else(|| {
            NodeCompatError::new(
                "ERR_PACKAGE_IMPORT_NOT_DEFINED",
                format!("package {} does not define imports", owner.manifest.id.name),
            )
        })?;
        let mapping = imports.as_object().ok_or_else(|| {
            NodeCompatError::new(
                "ERR_INVALID_PACKAGE_CONFIG",
                "package.json imports must be an object",
            )
        })?;
        let target = mapping
            .iter()
            .find(|(key, _)| key == specifier)
            .map(|(_, value)| value)
            .ok_or_else(|| {
                NodeCompatError::new(
                    "ERR_PACKAGE_IMPORT_NOT_DEFINED",
                    format!("package import {specifier:?} is not defined"),
                )
            })?;
        let selected = self
            .select_conditional_target(target, mode)?
            .ok_or_else(|| {
                NodeCompatError::new(
                    "ERR_PACKAGE_IMPORT_NOT_DEFINED",
                    format!("no configured condition matches package import {specifier:?}"),
                )
            })?;
        if selected.starts_with("./") {
            self.resolve_package_target(owner, &selected)
        } else if selected.starts_with("node:") || is_bare_specifier(&selected) {
            self.resolve_from_canonical_referrer(referrer, &selected, mode, depth + 1)
        } else {
            Err(NodeCompatError::new(
                "ERR_INVALID_PACKAGE_TARGET",
                format!("invalid package imports target {selected:?}"),
            ))
        }
    }

    fn resolve_package_entry(
        &self,
        package: &PackageEntry,
        subpath: &str,
        mode: ResolutionMode,
    ) -> Result<ResolvedNodeModule, NodeCompatError> {
        if let Some(exports) = &package.manifest.exports {
            let key = if subpath.is_empty() {
                "."
            } else {
                // subpath arrives without a leading "./".
                return self.resolve_exports(package, &format!("./{subpath}"), exports, mode);
            };
            let selected = self
                .select_exports(exports, key, mode)?
                .ok_or_else(|| package_path_not_exported(package, key))?;
            return self.resolve_package_target(package, &selected);
        }

        let target = if subpath.is_empty() {
            let main = package.manifest.main.as_deref().unwrap_or("index.js");
            if main.starts_with("./") {
                main.to_owned()
            } else {
                format!("./{main}")
            }
        } else {
            format!("./{subpath}")
        };
        self.resolve_legacy_package_target(package, &target, mode)
    }

    fn resolve_legacy_package_target(
        &self,
        package: &PackageEntry,
        target: &str,
        mode: ResolutionMode,
    ) -> Result<ResolvedNodeModule, NodeCompatError> {
        match self.resolve_package_target(package, target) {
            Ok(resolved) => Ok(resolved),
            Err(error)
                if mode == ResolutionMode::Require
                    && error.code() == "ERR_MODULE_NOT_FOUND"
                    && Path::new(target).extension().is_none()
                    && !target.ends_with('/') =>
            {
                // The initial host profile does not implement Node's full
                // extension search. It does retain the .js fallback required
                // by legacy CommonJS package main/subpath resolution.
                self.resolve_package_target(package, &format!("{target}.js"))
            }
            Err(error) => Err(error),
        }
    }

    fn resolve_exports(
        &self,
        package: &PackageEntry,
        key: &str,
        exports: &OrderedJson,
        mode: ResolutionMode,
    ) -> Result<ResolvedNodeModule, NodeCompatError> {
        let selected = self
            .select_exports(exports, key, mode)?
            .ok_or_else(|| package_path_not_exported(package, key))?;
        self.resolve_package_target(package, &selected)
    }

    fn select_exports(
        &self,
        exports: &OrderedJson,
        key: &str,
        mode: ResolutionMode,
    ) -> Result<Option<String>, NodeCompatError> {
        match exports {
            OrderedJson::String(target) if key == "." => Ok(Some(target.clone())),
            OrderedJson::String(_) => Ok(None),
            OrderedJson::Object(entries) => {
                let is_subpath_map = entries.iter().any(|(entry, _)| entry.starts_with('.'));
                if is_subpath_map {
                    if entries.iter().any(|(entry, _)| !entry.starts_with('.')) {
                        return Err(NodeCompatError::new(
                            "ERR_INVALID_PACKAGE_CONFIG",
                            "package exports cannot mix subpath keys and condition keys",
                        ));
                    }
                    let Some((_, value)) = entries.iter().find(|(entry, _)| entry == key) else {
                        return Ok(None);
                    };
                    self.select_conditional_target(value, mode)
                } else if key == "." {
                    self.select_conditional_target(exports, mode)
                } else {
                    Ok(None)
                }
            }
            OrderedJson::Null => Ok(None),
            _ => Err(NodeCompatError::new(
                "ERR_INVALID_PACKAGE_CONFIG",
                "package exports must be a string or an object",
            )),
        }
    }

    fn select_conditional_target(
        &self,
        value: &OrderedJson,
        mode: ResolutionMode,
    ) -> Result<Option<String>, NodeCompatError> {
        match value {
            OrderedJson::String(target) => Ok(Some(target.clone())),
            OrderedJson::Object(entries) => {
                for (condition, target) in entries {
                    if self.condition_enabled(condition, mode)
                        && let Some(selected) = self.select_conditional_target(target, mode)?
                    {
                        return Ok(Some(selected));
                    }
                }
                Ok(None)
            }
            OrderedJson::Null => Ok(None),
            OrderedJson::Array => Err(NodeCompatError::new(
                "ERR_UNSUPPORTED_PACKAGE_TARGET",
                "array package targets are outside the initial Node compatibility profile",
            )),
            _ => Err(NodeCompatError::new(
                "ERR_INVALID_PACKAGE_CONFIG",
                "conditional package target must be a string, object or null",
            )),
        }
    }

    fn condition_enabled(&self, condition: &str, mode: ResolutionMode) -> bool {
        match condition {
            "default" => true,
            "import" => mode == ResolutionMode::Import,
            "require" => mode == ResolutionMode::Require,
            "node" => self.config.node_profile && self.config.node_adapters_registered,
            "browser" | "node-addons" => false,
            "ogma" | "development" | "production" => self
                .config
                .conditions
                .iter()
                .any(|enabled| enabled == condition),
            _ => false,
        }
    }

    fn resolve_relative(
        &self,
        referrer: &Path,
        owner: Option<&PackageEntry>,
        specifier: &str,
    ) -> Result<ResolvedNodeModule, NodeCompatError> {
        if !(specifier.starts_with("./") || specifier.starts_with("../")) {
            return Err(NodeCompatError::new(
                "ERR_INVALID_MODULE_SPECIFIER",
                format!("unsupported module specifier {specifier:?}"),
            ));
        }
        let base = referrer.parent().ok_or_else(|| {
            NodeCompatError::new(
                "ERR_MODULE_NOT_FOUND",
                "module referrer has no parent directory",
            )
        })?;
        let allowed_root = owner
            .map(|item| item.root.as_path())
            .unwrap_or(self.graph.project_root());
        let canonical = self.graph.canonical_module_file(
            base.join(specifier),
            allowed_root,
            "ERR_MODULE_NOT_FOUND",
        )?;
        let format = classify_format(
            &canonical,
            owner
                .map(|item| item.manifest.package_type)
                .unwrap_or(PackageType::CommonJs),
        )?;
        Ok(ResolvedNodeModule {
            identity: ModuleIdentity::File(canonical.clone()),
            format,
            filename: Some(canonical),
            package: owner.map(|item| item.manifest.id.clone()),
        })
    }

    fn resolve_package_target(
        &self,
        package: &PackageEntry,
        target: &str,
    ) -> Result<ResolvedNodeModule, NodeCompatError> {
        if !target.starts_with("./") || target.contains('\0') || target.contains('\\') {
            return Err(NodeCompatError::new(
                "ERR_INVALID_PACKAGE_TARGET",
                format!("package target {target:?} must be a relative forward-slash path"),
            ));
        }
        let relative = Path::new(target);
        if relative.components().any(|component| {
            matches!(
                component,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        }) {
            return Err(NodeCompatError::new(
                "ERR_INVALID_PACKAGE_TARGET",
                format!("package target {target:?} escapes or re-enters its package root"),
            ));
        }
        let canonical = self.graph.canonical_module_file(
            package.root.join(relative),
            &package.root,
            "ERR_MODULE_NOT_FOUND",
        )?;
        let format = classify_format(&canonical, package.manifest.package_type)?;
        Ok(ResolvedNodeModule {
            identity: ModuleIdentity::File(canonical.clone()),
            format,
            filename: Some(canonical),
            package: Some(package.manifest.id.clone()),
        })
    }
}

/// A require() resolver permanently bound to the parent file supplied by the host.
pub struct BoundRequire<'a> {
    resolver: &'a NodePackageResolver,
    parent: PathBuf,
}

impl BoundRequire<'_> {
    /// Resolves a require() specifier relative to the original parent file.
    pub fn resolve(&self, specifier: &str) -> Result<ResolvedNodeModule, NodeCompatError> {
        validate_specifier(specifier)?;
        self.resolver.resolve_from_canonical_referrer(
            &self.parent,
            specifier,
            ResolutionMode::Require,
            0,
        )
    }

    /// Resolves and loads one CommonJS specifier through a host-supplied evaluator.
    ///
    /// The parent binding is fixed when this require function is created.
    /// The evaluator can recursively invoke another bound require using the
    /// same cache to preserve CommonJS cycle semantics.
    pub fn require_with<T, E>(
        &self,
        cache: &mut CommonJsModuleCache<T>,
        specifier: &str,
        initial_exports: T,
        evaluate: impl FnOnce(&mut CommonJsModuleCache<T>, &ModuleIdentity) -> Result<(), E>,
    ) -> Result<T, E>
    where
        T: Clone,
        E: From<NodeCompatError>,
    {
        let resolved = self.resolve(specifier).map_err(E::from)?;
        cache.require_with(&resolved, initial_exports, evaluate)
    }

    /// Returns the canonical parent filename used by this bound require function.
    #[must_use]
    pub fn parent(&self) -> &Path {
        &self.parent
    }
}

fn file_url_to_path(value: &str) -> Result<PathBuf, NodeCompatError> {
    let invalid = || {
        NodeCompatError::new(
            "ERR_INVALID_ARG_VALUE",
            "createRequire parent must be an absolute path or valid file URL",
        )
    };
    if !value
        .get(..5)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("file:"))
    {
        return Err(invalid());
    }

    let mut remainder = &value[5..];
    let mut authority = "";
    if let Some(after_slashes) = remainder.strip_prefix("//") {
        let separator = after_slashes.find('/').ok_or_else(invalid)?;
        authority = &after_slashes[..separator];
        remainder = &after_slashes[separator..];
        if authority.contains('@') || authority.contains(':') {
            return Err(invalid());
        }
    }
    if !remainder.starts_with('/') || remainder.contains('?') || remainder.contains('#') {
        return Err(invalid());
    }

    let bytes = remainder.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let byte = if bytes[index] == b'%' {
            if index + 2 >= bytes.len() {
                return Err(invalid());
            }
            let high = hex_value(bytes[index + 1]).ok_or_else(invalid)?;
            let low = hex_value(bytes[index + 2]).ok_or_else(invalid)?;
            let value = (high << 4) | low;
            if matches!(value, b'/' | b'\\' | 0) {
                return Err(invalid());
            }
            index += 3;
            value
        } else {
            let value = bytes[index];
            index += 1;
            value
        };
        decoded.push(byte);
    }
    let decoded_path = String::from_utf8(decoded).map_err(|_| invalid())?;
    if decoded_path.contains('\0') {
        return Err(invalid());
    }

    #[cfg(windows)]
    let decoded_path = {
        let mut path = decoded_path;
        if authority.is_empty() || authority.eq_ignore_ascii_case("localhost") {
            if path.len() >= 3
                && path.as_bytes()[0] == b'/'
                && path.as_bytes()[1].is_ascii_alphabetic()
                && path.as_bytes()[2] == b':'
            {
                path.remove(0);
            }
            path.replace('/', "\\")
        } else {
            format!(
                "\\\\{}\\{}",
                authority,
                path.trim_start_matches('/').replace('/', "\\")
            )
        }
    };

    #[cfg(not(windows))]
    if !authority.is_empty() && !authority.eq_ignore_ascii_case("localhost") {
        return Err(invalid());
    }

    let path = PathBuf::from(decoded_path);
    if !path.is_absolute() {
        return Err(invalid());
    }
    Ok(path)
}

fn hex_value(value: u8) -> Option<u8> {
    match value {
        b'0'..=b'9' => Some(value - b'0'),
        b'a'..=b'f' => Some(value - b'a' + 10),
        b'A'..=b'F' => Some(value - b'A' + 10),
        _ => None,
    }
}

fn package_path_not_exported(package: &PackageEntry, key: &str) -> NodeCompatError {
    NodeCompatError::new(
        "ERR_PACKAGE_PATH_NOT_EXPORTED",
        format!("package {} does not export {key}", package.manifest.id.name),
    )
}

fn validate_specifier(specifier: &str) -> Result<(), NodeCompatError> {
    if specifier.is_empty()
        || specifier.contains('\0')
        || specifier.contains('\\')
        || specifier.chars().any(char::is_whitespace)
    {
        return Err(NodeCompatError::new(
            "ERR_INVALID_MODULE_SPECIFIER",
            format!("invalid module specifier {specifier:?}"),
        ));
    }
    Ok(())
}

fn is_bare_specifier(specifier: &str) -> bool {
    !specifier.starts_with("./")
        && !specifier.starts_with("../")
        && !specifier.starts_with('/')
        && !specifier.starts_with('#')
        && !specifier.contains(':')
}

fn split_package_specifier(specifier: &str) -> Result<(String, String), NodeCompatError> {
    let parts: Vec<_> = specifier.split('/').collect();
    if specifier.starts_with('@') {
        if parts.len() < 2 || parts[0].len() <= 1 || parts[1].is_empty() {
            return Err(NodeCompatError::new(
                "ERR_INVALID_MODULE_SPECIFIER",
                format!("invalid scoped package specifier {specifier:?}"),
            ));
        }
        let name = format!("{}/{}", parts[0], parts[1]);
        let subpath = if parts.len() > 2 {
            specifier[name.len() + 1..].to_owned()
        } else {
            String::new()
        };
        Ok((name, subpath))
    } else {
        if parts[0].is_empty() {
            return Err(NodeCompatError::new(
                "ERR_INVALID_MODULE_SPECIFIER",
                format!("invalid package specifier {specifier:?}"),
            ));
        }
        let subpath = if parts.len() > 1 {
            specifier[parts[0].len() + 1..].to_owned()
        } else {
            String::new()
        };
        Ok((parts[0].to_owned(), subpath))
    }
}

fn classify_format(
    path: &Path,
    package_type: PackageType,
) -> Result<ModuleFormat, NodeCompatError> {
    match path.extension().and_then(|extension| extension.to_str()) {
        Some("mjs") => Ok(ModuleFormat::EcmaScript),
        Some("cjs") => Ok(ModuleFormat::CommonJs),
        Some("js") if package_type == PackageType::EcmaScript => Ok(ModuleFormat::EcmaScript),
        Some("js") => Ok(ModuleFormat::CommonJs),
        _ => Err(NodeCompatError::new(
            "ERR_UNKNOWN_FILE_EXTENSION",
            format!("unsupported module file extension: {}", path.display()),
        )),
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use super::*;
    #[cfg(unix)]
    use crate::package::{AuthorizedPackage, StdPackageFileSystem};
    #[cfg(unix)]
    use std::fs;
    #[cfg(unix)]
    use std::path::PathBuf;
    #[cfg(unix)]
    use std::time::{SystemTime, UNIX_EPOCH};

    #[cfg(unix)]
    fn fixture() -> (PathBuf, NodePackageResolver) {
        use std::os::unix::fs::symlink;

        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let root = std::env::temp_dir().join(format!("ogma-node-resolver-{nonce}"));
        let node_modules = root.join("node_modules");
        let store = node_modules.join(".pnpm");
        fs::create_dir_all(&store).expect("store");

        let package_root = store.join("fixture@1.0.0/node_modules/fixture");
        fs::create_dir_all(&package_root).expect("package root");
        fs::write(
            package_root.join("package.json"),
            r##"{
              "name":"fixture","version":"1.0.0","type":"module",
              "main":"./main.cjs",
              "imports":{"#internal":"./internal.mjs"},
              "exports":{
                ".":{"node":"./node.mjs","import":"./import.mjs","require":"./require.cjs","default":"./default.mjs"},
                "./public":"./public.mjs"
              }
            }"##,
        ).expect("manifest");
        for name in [
            "node.mjs",
            "import.mjs",
            "default.mjs",
            "internal.mjs",
            "public.mjs",
        ] {
            fs::write(package_root.join(name), "export default 1;").expect("ESM file");
        }
        fs::write(package_root.join("require.cjs"), "module.exports = 1;").expect("CJS file");
        symlink(&package_root, node_modules.join("fixture")).expect("root symlink");
        let entry = root.join("entry.cjs");
        fs::write(&entry, "").expect("entry");
        let graph = PackageGraph::from_pnpm(
            Box::new(StdPackageFileSystem),
            &node_modules,
            [AuthorizedPackage::root("fixture", "1.0.0").expect("authorized package")],
        )
        .expect("authorized graph");
        let resolver = NodePackageResolver::new(
            graph,
            ResolverConfig {
                node_profile: true,
                node_adapters_registered: true,
                conditions: vec![],
            },
        )
        .expect("resolver");
        (root, resolver)
    }

    #[cfg(unix)]
    #[test]
    fn conditional_exports_preserve_package_order_and_active_mode() {
        let (root, resolver) = fixture();
        let entry = root.join("entry.cjs");
        let result = resolver
            .resolve(&entry, "fixture", ResolutionMode::Import)
            .expect("import resolution");
        assert_eq!(result.format, ModuleFormat::EcmaScript);
        assert!(result.filename.expect("filename").ends_with("node.mjs"));
        let result = resolver
            .resolve(&entry, "fixture", ResolutionMode::Require)
            .expect("require resolution");
        assert_eq!(result.format, ModuleFormat::EcmaScript);
        assert!(result.filename.expect("filename").ends_with("node.mjs"));
        fs::remove_dir_all(root).expect("cleanup");
    }

    #[cfg(unix)]
    #[test]
    fn explicit_node_condition_requires_node_profile() {
        let (root, resolver) = fixture();
        let graph = resolver.graph;
        let resolver = NodePackageResolver::new(graph, ResolverConfig::default())
            .expect("resolver without Node profile");
        let entry = root.join("entry.cjs");
        let result = resolver
            .resolve(&entry, "fixture", ResolutionMode::Import)
            .expect("resolution");
        assert!(result.filename.expect("filename").ends_with("import.mjs"));
        let required = resolver
            .resolve(&entry, "fixture", ResolutionMode::Require)
            .expect("require conditional branch");
        assert_eq!(required.format, ModuleFormat::CommonJs);
        assert!(
            required
                .filename
                .expect("require filename")
                .ends_with("require.cjs")
        );
        fs::remove_dir_all(root).expect("cleanup");
    }

    #[cfg(unix)]
    #[test]
    fn exports_encapsulation_does_not_fall_back_to_private_files_or_main() {
        let (root, resolver) = fixture();
        let entry = root.join("entry.cjs");
        let error = resolver
            .resolve(&entry, "fixture/private", ResolutionMode::Require)
            .expect_err("private path denied");
        assert_eq!(error.code(), "ERR_PACKAGE_PATH_NOT_EXPORTED");
        fs::remove_dir_all(root).expect("cleanup");
    }

    #[cfg(unix)]
    #[test]
    fn imports_map_is_resolved_only_in_the_owning_package_scope() {
        let (root, resolver) = fixture();
        let package_entry = root.join("node_modules/fixture/importer.mjs");
        fs::write(&package_entry, "").expect("package entry");
        let result = resolver
            .resolve(&package_entry, "#internal", ResolutionMode::Import)
            .expect("imports resolution");
        assert_eq!(result.format, ModuleFormat::EcmaScript);
        assert!(result.filename.expect("filename").ends_with("internal.mjs"));
        fs::remove_dir_all(root).expect("cleanup");
    }

    #[cfg(unix)]
    #[test]
    fn invalid_package_manifest_fails_before_resolution() {
        let (root, resolver) = fixture();
        drop(resolver);
        let package_manifest =
            root.join("node_modules/.pnpm/fixture@1.0.0/node_modules/fixture/package.json");
        fs::write(
            &package_manifest,
            r#"{"name":"fixture","version":"1.0.0","type":17}"#,
        )
        .expect("invalid manifest fixture");
        let error = PackageGraph::from_pnpm(
            Box::new(StdPackageFileSystem),
            root.join("node_modules"),
            [AuthorizedPackage::root("fixture", "1.0.0").expect("authorization")],
        )
        .expect_err("invalid package type must fail closed");
        assert_eq!(error.code(), "ERR_INVALID_PACKAGE_CONFIG");
        fs::remove_dir_all(root).expect("cleanup");
    }

    #[cfg(unix)]
    #[test]
    fn relative_project_import_cannot_bypass_package_graph_allowlist() {
        use std::os::unix::fs::symlink;

        let (root, resolver) = fixture();
        let unknown_store_package =
            root.join("node_modules/.pnpm/unknown@1.0.0/node_modules/unknown");
        fs::create_dir_all(&unknown_store_package).expect("unknown package root");
        fs::write(
            unknown_store_package.join("package.json"),
            r#"{"name":"unknown","version":"1.0.0"}"#,
        )
        .expect("unknown manifest");
        fs::write(
            unknown_store_package.join("index.js"),
            "module.exports = 1;",
        )
        .expect("unknown entry");
        symlink(&unknown_store_package, root.join("node_modules/unknown"))
            .expect("unknown package symlink");

        let error = resolver
            .resolve(
                root.join("entry.cjs"),
                "./node_modules/unknown/index.js",
                ResolutionMode::Require,
            )
            .expect_err("relative path must not bypass package authorization");
        assert_eq!(error.code(), "ERR_OGMA_PACKAGE_GRAPH");
        fs::remove_dir_all(root).expect("cleanup");
    }

    #[cfg(unix)]
    #[test]
    fn project_relative_path_cannot_bypass_an_authorized_packages_exports_map() {
        let (root, resolver) = fixture();
        let private =
            root.join("node_modules/.pnpm/fixture@1.0.0/node_modules/fixture/private.mjs");
        fs::write(&private, "export default 'private';").expect("private package file");

        let error = resolver
            .resolve(
                root.join("entry.cjs"),
                "./node_modules/fixture/private.mjs",
                ResolutionMode::Import,
            )
            .expect_err("relative path cannot bypass the authorized package exports map");
        assert_eq!(error.code(), "ERR_OGMA_PACKAGE_GRAPH");
        fs::remove_dir_all(root).expect("cleanup");
    }

    #[cfg(unix)]
    #[test]
    fn commonjs_legacy_main_and_subpath_use_the_js_extension_fallback() {
        use std::os::unix::fs::symlink;

        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let root = std::env::temp_dir().join(format!("ogma-node-legacy-main-{nonce}"));
        let node_modules = root.join("node_modules");
        let store = node_modules.join(".pnpm");
        fs::create_dir_all(&store).expect("store");
        let package_root = store.join("legacy@1.0.0/node_modules/legacy");
        fs::create_dir_all(&package_root).expect("legacy package root");
        fs::write(
            package_root.join("package.json"),
            r#"{"name":"legacy","version":"1.0.0","main":"legacy-entry"}"#,
        )
        .expect("legacy manifest");
        fs::write(
            package_root.join("legacy-entry.js"),
            "module.exports = 'legacy';",
        )
        .expect("legacy entry");
        fs::write(
            package_root.join("legacy-subpath.js"),
            "module.exports = 'subpath';",
        )
        .expect("legacy subpath");
        symlink(&package_root, node_modules.join("legacy")).expect("root link");
        let referrer = root.join("entry.cjs");
        fs::write(&referrer, "").expect("project referrer");

        let graph = PackageGraph::from_pnpm(
            Box::new(StdPackageFileSystem),
            &node_modules,
            [AuthorizedPackage::root("legacy", "1.0.0").expect("authorization")],
        )
        .expect("legacy pnpm graph");
        let resolver =
            NodePackageResolver::new(graph, ResolverConfig::default()).expect("resolver");

        let main = resolver
            .resolve(&referrer, "legacy", ResolutionMode::Require)
            .expect("legacy main .js fallback");
        let canonical_main = package_root
            .join("legacy-entry.js")
            .canonicalize()
            .expect("canonical legacy main");
        assert_eq!(main.filename(), Some(canonical_main.as_path()));
        assert_eq!(main.format(), ModuleFormat::CommonJs);

        let subpath = resolver
            .resolve(&referrer, "legacy/legacy-subpath", ResolutionMode::Require)
            .expect("legacy subpath .js fallback");
        let canonical_subpath = package_root
            .join("legacy-subpath.js")
            .canonicalize()
            .expect("canonical legacy subpath");
        assert_eq!(subpath.filename(), Some(canonical_subpath.as_path()));

        let esm = resolver
            .resolve(&referrer, "legacy/legacy-subpath", ResolutionMode::Import)
            .expect_err("extension fallback is not enabled for import mode");
        assert_eq!(esm.code(), "ERR_MODULE_NOT_FOUND");
        fs::remove_dir_all(root).expect("cleanup");
    }

    #[cfg(unix)]
    #[test]
    fn package_self_reference_obeys_its_own_exports_map() {
        let (root, resolver) = fixture();
        let package_entry = root.join("node_modules/fixture/importer.mjs");
        fs::write(&package_entry, "").expect("package entry");

        let public = resolver
            .resolve(&package_entry, "fixture/public", ResolutionMode::Import)
            .expect("self-reference public export");
        assert!(
            public
                .filename
                .as_ref()
                .expect("public filename")
                .ends_with("public.mjs")
        );
        let relative = resolver
            .resolve(&package_entry, "./public.mjs", ResolutionMode::Import)
            .expect("relative module resolution");
        assert_eq!(public.identity, relative.identity);

        let private = resolver
            .resolve(&package_entry, "fixture/private", ResolutionMode::Import)
            .expect_err("self-reference must not bypass exports encapsulation");
        assert_eq!(private.code(), "ERR_PACKAGE_PATH_NOT_EXPORTED");
        fs::remove_dir_all(root).expect("cleanup");
    }

    #[cfg(unix)]
    #[test]
    fn bare_builtin_alias_and_node_prefix_resolve_to_the_same_identity() {
        let (root, resolver) = fixture();
        let entry = root.join("entry.cjs");
        let bare = resolver
            .resolve(&entry, "util", ResolutionMode::Require)
            .expect("bare builtin");
        let prefixed = resolver
            .resolve(&entry, "node:util", ResolutionMode::Require)
            .expect("prefixed builtin");
        assert_eq!(bare.identity, prefixed.identity);
        assert_eq!(
            bare.identity,
            ModuleIdentity::Builtin("node:util".to_owned())
        );
        fs::remove_dir_all(root).expect("cleanup");
    }

    #[cfg(unix)]
    #[test]
    fn unknown_node_builtin_fails_without_package_fallback() {
        let (root, resolver) = fixture();
        let entry = root.join("entry.cjs");
        let error = resolver
            .resolve(&entry, "node:not-a-builtin", ResolutionMode::Require)
            .expect_err("unknown builtin");
        assert_eq!(error.code(), "ERR_UNKNOWN_BUILTIN_MODULE");
        fs::remove_dir_all(root).expect("cleanup");
    }

    #[cfg(unix)]
    #[test]
    fn create_require_driver_uses_the_bound_parent_and_builtin_cache() {
        use crate::commonjs::CommonJsModuleCache;

        let (root, resolver) = fixture();
        let entry = root.join("entry.cjs");
        let require = resolver.create_require(&entry).expect("createRequire");
        let builtin = require.resolve("util").expect("builtin alias");
        let mut cache = CommonJsModuleCache::new();
        cache
            .cache_builtin(&builtin, "cached util")
            .expect("builtin cache");
        let exports = require
            .require_with(
                &mut cache,
                "node:util",
                "initial",
                |_cache, _identity| -> Result<(), NodeCompatError> {
                    panic!("registered builtin value should be returned from the cache");
                },
            )
            .expect("require builtin");
        assert_eq!(exports, "cached util");
        fs::remove_dir_all(root).expect("cleanup");
    }

    #[cfg(unix)]
    #[test]
    fn create_require_accepts_a_nonexistent_absolute_parent_in_an_authorized_directory() {
        let (root, resolver) = fixture();
        let directory = root.join("generated");
        fs::create_dir_all(&directory).expect("generated directory");
        let sibling = directory.join("dependency.cjs");
        fs::write(&sibling, "module.exports = 1;").expect("sibling module");
        let parent = directory.join("not-created-yet.cjs");

        let require = resolver.create_require(&parent).expect("createRequire");
        assert_eq!(
            require.parent(),
            directory
                .canonicalize()
                .expect("canonical directory")
                .join("not-created-yet.cjs")
        );
        assert_eq!(
            require
                .resolve("./dependency.cjs")
                .expect("relative sibling")
                .identity,
            ModuleIdentity::File(sibling.canonicalize().expect("canonical sibling"))
        );
        fs::remove_dir_all(root).expect("cleanup");
    }

    #[cfg(unix)]
    #[test]
    fn create_require_accepts_percent_encoded_file_urls() {
        let (root, resolver) = fixture();
        let directory = root.join("url parent");
        fs::create_dir_all(&directory).expect("URL parent directory");
        let parent = directory.join("entry.cjs");
        fs::write(&parent, "").expect("parent file");
        let file_url = format!("file://{}", parent.to_string_lossy().replace(' ', "%20"));

        let require = resolver
            .create_require_from_file_url(&file_url)
            .expect("file URL createRequire");
        assert_eq!(
            require.parent(),
            parent.canonicalize().expect("canonical parent")
        );
        fs::remove_dir_all(root).expect("cleanup");
    }

    #[cfg(unix)]
    #[test]
    fn create_require_rejects_relative_paths_and_non_file_urls() {
        let (root, resolver) = fixture();
        let relative = resolver
            .create_require("entry.cjs")
            .err()
            .expect("relative path rejected");
        assert_eq!(relative.code(), "ERR_INVALID_ARG_VALUE");

        let remote_url = resolver
            .create_require_from_file_url("https://example.test/entry.cjs")
            .err()
            .expect("non-file URL rejected");
        assert_eq!(remote_url.code(), "ERR_INVALID_ARG_VALUE");
        fs::remove_dir_all(root).expect("cleanup");
    }

    #[cfg(unix)]
    #[test]
    fn create_require_is_bound_to_an_explicit_parent() {
        let (root, resolver) = fixture();
        let entry = root.join("entry.cjs");
        let require = resolver.create_require(&entry).expect("createRequire");
        assert_eq!(
            require.parent(),
            entry.canonicalize().expect("canonical parent")
        );
        assert_eq!(
            require.resolve("node:util").expect("builtin").format,
            ModuleFormat::Builtin
        );
        fs::remove_dir_all(root).expect("cleanup");
    }
}
