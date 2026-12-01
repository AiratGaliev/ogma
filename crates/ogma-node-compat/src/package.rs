use crate::error::NodeCompatError;
use serde::de::{IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Read-only filesystem metadata returned by a host package filesystem capability.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PackageFileMetadata {
    /// True when the path resolves to a regular file.
    pub is_file: bool,
    /// True when the path resolves to a directory.
    pub is_dir: bool,
    /// True when the final path component is a symbolic link.
    pub is_symlink: bool,
}

/// Read-only filesystem capability used to inspect an authorized package graph.
///
/// Implementations must not provide network access or access paths outside the
/// host-selected project root. Directory entries must be absolute paths and
/// must preserve symbolic-link identity for symlink_metadata().
pub trait PackageFileSystem {
    /// Resolves a path and follows symbolic links, failing on broken links and cycles.
    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf>;

    /// Reads metadata without following the final symbolic link.
    fn symlink_metadata(&self, path: &Path) -> io::Result<PackageFileMetadata>;

    /// Reads metadata after following symbolic links.
    fn metadata(&self, path: &Path) -> io::Result<PackageFileMetadata>;

    /// Lists direct children as absolute paths in deterministic lexical order.
    fn read_dir(&self, path: &Path) -> io::Result<Vec<PathBuf>>;

    /// Reads one UTF-8 manifest file.
    fn read_to_string(&self, path: &Path) -> io::Result<String>;
}

/// Standard read-only filesystem adapter for hosts that explicitly grant OS path access.
#[derive(Clone, Copy, Debug, Default)]
pub struct StdPackageFileSystem;

impl PackageFileSystem for StdPackageFileSystem {
    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
        fs::canonicalize(path)
    }

    fn symlink_metadata(&self, path: &Path) -> io::Result<PackageFileMetadata> {
        let metadata = fs::symlink_metadata(path)?;
        Ok(PackageFileMetadata {
            is_file: metadata.is_file(),
            is_dir: metadata.is_dir(),
            is_symlink: metadata.file_type().is_symlink(),
        })
    }

    fn metadata(&self, path: &Path) -> io::Result<PackageFileMetadata> {
        let metadata = fs::metadata(path)?;
        Ok(PackageFileMetadata {
            is_file: metadata.is_file(),
            is_dir: metadata.is_dir(),
            is_symlink: false,
        })
    }

    fn read_dir(&self, path: &Path) -> io::Result<Vec<PathBuf>> {
        let mut entries = fs::read_dir(path)?
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<Result<Vec<_>, _>>()?;
        entries.sort();
        Ok(entries)
    }

    fn read_to_string(&self, path: &Path) -> io::Result<String> {
        fs::read_to_string(path)
    }
}

/// A package identity pinned by the host-authorized package graph.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct PackageId {
    /// Exact package name, including the scope for scoped packages.
    pub name: String,
    /// Exact semantic version declared by the package manifest.
    pub version: String,
}

impl PackageId {
    /// Constructs a package identity after validating its name and version.
    pub fn new(
        name: impl Into<String>,
        version: impl Into<String>,
    ) -> Result<Self, NodeCompatError> {
        let name = name.into();
        let version = version.into();
        validate_package_name(&name)?;
        if version.is_empty()
            || version.contains('/')
            || version.contains('\\')
            || version.contains('\0')
            || version.chars().any(char::is_whitespace)
        {
            return Err(NodeCompatError::new(
                "ERR_OGMA_INVALID_PACKAGE_ID",
                "package version must be a non-empty version token",
            ));
        }
        Ok(Self { name, version })
    }
}

/// One exact package authorized by the embedding host.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AuthorizedPackage {
    /// Exact package identity.
    pub package: PackageId,
    /// Whether this package must be linked from the project root.
    pub root_dependency: bool,
}

impl AuthorizedPackage {
    /// Creates a direct dependency authorization.
    pub fn root(
        name: impl Into<String>,
        version: impl Into<String>,
    ) -> Result<Self, NodeCompatError> {
        Ok(Self {
            package: PackageId::new(name, version)?,
            root_dependency: true,
        })
    }

    /// Creates a transitive dependency authorization.
    pub fn transitive(
        name: impl Into<String>,
        version: impl Into<String>,
    ) -> Result<Self, NodeCompatError> {
        Ok(Self {
            package: PackageId::new(name, version)?,
            root_dependency: false,
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PackageType {
    CommonJs,
    EcmaScript,
}

#[derive(Clone, Debug)]
pub(crate) struct PackageManifest {
    pub(crate) id: PackageId,
    pub(crate) package_type: PackageType,
    pub(crate) main: Option<String>,
    pub(crate) exports: Option<OrderedJson>,
    pub(crate) imports: Option<OrderedJson>,
}

#[derive(Clone, Debug)]
pub(crate) struct PackageEntry {
    pub(crate) root: PathBuf,
    pub(crate) manifest: PackageManifest,
}

/// Explicitly authorized, validated pnpm isolated-linker package graph.
pub struct PackageGraph {
    filesystem: Box<dyn PackageFileSystem>,
    project_root: PathBuf,
    node_modules: PathBuf,
    store_root: PathBuf,
    packages: HashMap<PackageId, PackageEntry>,
    package_by_root: HashMap<PathBuf, PackageId>,
    root_dependencies: HashSet<PackageId>,
}

impl fmt::Debug for PackageGraph {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PackageGraph")
            .field("project_root", &self.project_root)
            .field("node_modules", &self.node_modules)
            .field("store_root", &self.store_root)
            .field("authorized_package_count", &self.packages.len())
            .finish()
    }
}

impl PackageGraph {
    /// Opens a pnpm isolated-linker tree through an explicit host filesystem capability.
    ///
    /// Every authorized package must exist under node_modules/.pnpm. Root
    /// dependencies must be linked from node_modules; transitive dependencies
    /// must be linked from an authorized package's nested node_modules folder.
    /// The graph never reads a lockfile or discovers unlisted package identities.
    pub fn from_pnpm(
        filesystem: Box<dyn PackageFileSystem>,
        node_modules: impl AsRef<Path>,
        authorized: impl IntoIterator<Item = AuthorizedPackage>,
    ) -> Result<Self, NodeCompatError> {
        let node_modules = node_modules.as_ref();
        let node_modules_metadata = filesystem.symlink_metadata(node_modules).map_err(|error| {
            NodeCompatError::new(
                "ERR_OGMA_PACKAGE_GRAPH",
                format!(
                    "cannot inspect node_modules {}: {error}",
                    node_modules.display()
                ),
            )
        })?;
        if node_modules_metadata.is_symlink || !node_modules_metadata.is_dir {
            return Err(NodeCompatError::new(
                "ERR_OGMA_PACKAGE_GRAPH",
                "node_modules must be a real directory, not a symlink or file",
            ));
        }
        let node_modules = filesystem.canonicalize(node_modules).map_err(|error| {
            NodeCompatError::new(
                "ERR_OGMA_PACKAGE_GRAPH",
                format!("cannot canonicalize node_modules: {error}"),
            )
        })?;
        let project_root = node_modules
            .parent()
            .ok_or_else(|| {
                NodeCompatError::new(
                    "ERR_OGMA_PACKAGE_GRAPH",
                    "node_modules must have an explicit project parent",
                )
            })?
            .to_path_buf();

        let store_path = node_modules.join(".pnpm");
        let store_metadata = filesystem.symlink_metadata(&store_path).map_err(|error| {
            NodeCompatError::new(
                "ERR_OGMA_PACKAGE_GRAPH",
                format!("pnpm virtual store is unavailable: {error}"),
            )
        })?;
        if store_metadata.is_symlink || !store_metadata.is_dir {
            return Err(NodeCompatError::new(
                "ERR_OGMA_PACKAGE_GRAPH",
                "node_modules/.pnpm must be a real directory",
            ));
        }
        let store_root = filesystem.canonicalize(&store_path).map_err(|error| {
            NodeCompatError::new(
                "ERR_OGMA_PACKAGE_GRAPH",
                format!("cannot canonicalize pnpm virtual store: {error}"),
            )
        })?;
        if !store_root.starts_with(&node_modules) {
            return Err(NodeCompatError::new(
                "ERR_OGMA_PACKAGE_GRAPH",
                "pnpm virtual store resolves outside project node_modules",
            ));
        }

        let mut authorized: Vec<_> = authorized.into_iter().collect();
        for item in &authorized {
            // Public identity fields are convenient for read-only inspection,
            // but graph construction must revalidate values that may have
            // originated in an untrusted manifest or lockfile parser.
            PackageId::new(item.package.name.clone(), item.package.version.clone())?;
        }
        authorized.sort_by(|left, right| {
            left.package
                .name
                .cmp(&right.package.name)
                .then_with(|| left.package.version.cmp(&right.package.version))
                .then_with(|| right.root_dependency.cmp(&left.root_dependency))
        });

        let mut packages = HashMap::new();
        let mut package_by_root = HashMap::new();
        let mut root_dependencies = HashSet::new();
        for item in authorized {
            let root = locate_store_package(filesystem.as_ref(), &store_root, &item.package)?;
            let manifest = read_manifest(filesystem.as_ref(), &root)?;
            if manifest.id != item.package {
                return Err(NodeCompatError::new(
                    "ERR_OGMA_PACKAGE_GRAPH",
                    format!(
                        "authorized package {}@{} resolved to manifest {}@{}",
                        item.package.name,
                        item.package.version,
                        manifest.id.name,
                        manifest.id.version
                    ),
                ));
            }
            if item.root_dependency {
                let link = node_modules.join(&item.package.name);
                let target = canonical_package_link(filesystem.as_ref(), &link, &store_root)?;
                if target != root {
                    return Err(NodeCompatError::new(
                        "ERR_OGMA_PACKAGE_GRAPH",
                        format!(
                            "root dependency link {} does not target its authorized package",
                            link.display()
                        ),
                    ));
                }
                root_dependencies.insert(item.package.clone());
            }
            if package_by_root
                .insert(root.clone(), item.package.clone())
                .is_some()
            {
                return Err(NodeCompatError::new(
                    "ERR_OGMA_PACKAGE_GRAPH",
                    "multiple package identities resolved to the same virtual-store directory",
                ));
            }
            if packages
                .insert(item.package.clone(), PackageEntry { root, manifest })
                .is_some()
            {
                return Err(NodeCompatError::new(
                    "ERR_OGMA_PACKAGE_GRAPH",
                    format!(
                        "duplicate authorization for {}@{}",
                        item.package.name, item.package.version
                    ),
                ));
            }
        }

        let graph = Self {
            filesystem,
            project_root,
            node_modules,
            store_root,
            packages,
            package_by_root,
            root_dependencies,
        };
        graph.validate_root_links()?;
        graph.validate_nested_links()?;
        Ok(graph)
    }

    /// Returns the canonical project root that owns this package graph.
    #[must_use]
    pub fn project_root(&self) -> &Path {
        &self.project_root
    }

    /// Returns the validated pnpm virtual-store root.
    #[must_use]
    pub fn virtual_store_root(&self) -> &Path {
        &self.store_root
    }

    /// Returns the canonical root of an explicitly authorized package.
    #[must_use]
    pub fn package_root(&self, package: &PackageId) -> Option<&Path> {
        self.packages.get(package).map(|entry| entry.root.as_path())
    }

    pub(crate) fn package_for_referrer(&self, referrer: &Path) -> Option<&PackageEntry> {
        self.packages
            .values()
            .filter(|entry| referrer.starts_with(&entry.root))
            .max_by(|left, right| {
                left.root
                    .components()
                    .count()
                    .cmp(&right.root.components().count())
                    .then_with(|| left.manifest.id.name.cmp(&right.manifest.id.name))
                    .then_with(|| left.manifest.id.version.cmp(&right.manifest.id.version))
            })
    }

    pub(crate) fn canonical_referrer(&self, referrer: &Path) -> Result<PathBuf, NodeCompatError> {
        let canonical = self.filesystem.canonicalize(referrer).map_err(|error| {
            NodeCompatError::new(
                "ERR_MODULE_NOT_FOUND",
                format!("cannot resolve referrer {}: {error}", referrer.display()),
            )
        })?;
        if !canonical.starts_with(&self.project_root) {
            return Err(NodeCompatError::new(
                "ERR_OGMA_PACKAGE_GRAPH",
                "module referrer is outside the host-authorized project root",
            ));
        }
        if canonical.starts_with(&self.node_modules)
            && self.package_for_referrer(&canonical).is_none()
        {
            return Err(NodeCompatError::new(
                "ERR_OGMA_PACKAGE_GRAPH",
                "module referrer is inside node_modules but outside the host-authorized package graph",
            ));
        }
        let metadata = self.filesystem.metadata(&canonical).map_err(|error| {
            NodeCompatError::new(
                "ERR_MODULE_NOT_FOUND",
                format!("cannot inspect referrer {}: {error}", canonical.display()),
            )
        })?;
        if !metadata.is_file {
            return Err(NodeCompatError::new(
                "ERR_MODULE_NOT_FOUND",
                "module referrer must be an existing regular file",
            ));
        }
        Ok(canonical)
    }

    /// Canonicalizes an absolute createRequire parent path, allowing a not-yet-created file.
    ///
    /// Existing files follow the normal referrer checks. For a missing filename,
    /// the existing parent directory is canonicalized and must remain within the
    /// project root and, when under node_modules, inside an authorized package.
    pub(crate) fn canonical_require_parent(
        &self,
        parent: &Path,
    ) -> Result<PathBuf, NodeCompatError> {
        if !parent.is_absolute() {
            return Err(NodeCompatError::new(
                "ERR_INVALID_ARG_VALUE",
                "createRequire parent must be an absolute path or file URL",
            ));
        }

        match self.filesystem.symlink_metadata(parent) {
            Ok(_) => self.canonical_referrer(parent),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let filename = parent
                    .file_name()
                    .filter(|name| !name.is_empty() && *name != "." && *name != "..")
                    .ok_or_else(|| {
                        NodeCompatError::new(
                            "ERR_INVALID_ARG_VALUE",
                            "createRequire parent must identify a file path",
                        )
                    })?;
                let parent_dir = parent.parent().ok_or_else(|| {
                    NodeCompatError::new(
                        "ERR_INVALID_ARG_VALUE",
                        "createRequire parent path has no containing directory",
                    )
                })?;
                let canonical_dir = self.filesystem.canonicalize(parent_dir).map_err(|error| {
                    NodeCompatError::new(
                        "ERR_MODULE_NOT_FOUND",
                        format!(
                            "cannot resolve createRequire parent directory {}: {error}",
                            parent_dir.display()
                        ),
                    )
                })?;
                let metadata = self.filesystem.metadata(&canonical_dir).map_err(|error| {
                    NodeCompatError::new(
                        "ERR_MODULE_NOT_FOUND",
                        format!(
                            "cannot inspect createRequire parent directory {}: {error}",
                            canonical_dir.display()
                        ),
                    )
                })?;
                if !metadata.is_dir || !canonical_dir.starts_with(&self.project_root) {
                    return Err(NodeCompatError::new(
                        "ERR_OGMA_PACKAGE_GRAPH",
                        "createRequire parent directory is outside the host-authorized project root",
                    ));
                }
                if canonical_dir.starts_with(&self.node_modules)
                    && self.package_for_referrer(&canonical_dir).is_none()
                {
                    return Err(NodeCompatError::new(
                        "ERR_OGMA_PACKAGE_GRAPH",
                        "createRequire parent directory is inside an unauthorized node_modules package",
                    ));
                }
                Ok(canonical_dir.join(filename))
            }
            Err(error) => Err(NodeCompatError::new(
                "ERR_MODULE_NOT_FOUND",
                format!(
                    "cannot inspect createRequire parent {}: {error}",
                    parent.display()
                ),
            )),
        }
    }

    pub(crate) fn canonical_module_file(
        &self,
        path: PathBuf,
        allowed_root: &Path,
        missing_code: &'static str,
    ) -> Result<PathBuf, NodeCompatError> {
        let canonical = canonical_file(self.filesystem.as_ref(), path, allowed_root, missing_code)?;
        if allowed_root == self.project_root && canonical.starts_with(&self.node_modules) {
            return Err(NodeCompatError::new(
                "ERR_OGMA_PACKAGE_GRAPH",
                "project-relative module resolution cannot enter node_modules; resolve a package by its authorized specifier",
            ));
        }
        Ok(canonical)
    }

    pub(crate) fn package_dependency(
        &self,
        owner: Option<&PackageEntry>,
        name: &str,
    ) -> Result<&PackageEntry, NodeCompatError> {
        let base = match owner {
            Some(entry) => pnpm_node_modules_directory(entry)
                .map(Path::to_path_buf)
                .ok_or_else(|| {
                    NodeCompatError::new(
                        "ERR_OGMA_PACKAGE_GRAPH",
                        "authorized pnpm package root has no containing node_modules directory",
                    )
                })?,
            None => self.node_modules.clone(),
        };
        let package = self.package_link(&base, name)?;
        if owner.is_none() && !self.root_dependencies.contains(&package.manifest.id) {
            return Err(NodeCompatError::new(
                "ERR_OGMA_PACKAGE_GRAPH",
                format!(
                    "package {} is authorized only as a transitive dependency, not a project root dependency",
                    package.manifest.id.name
                ),
            ));
        }
        Ok(package)
    }

    fn package_link(&self, base: &Path, name: &str) -> Result<&PackageEntry, NodeCompatError> {
        validate_package_name(name)?;
        let link = base.join(name);
        let target = canonical_package_link(self.filesystem.as_ref(), &link, &self.store_root)?;
        let package_id = self.package_by_root.get(&target).ok_or_else(|| {
            NodeCompatError::new(
                "ERR_OGMA_PACKAGE_GRAPH",
                format!(
                    "package link {} targets a package outside the authorized graph",
                    link.display()
                ),
            )
        })?;
        if package_id.name != name {
            return Err(NodeCompatError::new(
                "ERR_OGMA_PACKAGE_GRAPH",
                format!(
                    "package link {} is named {name}, but its authorized target is {}",
                    link.display(),
                    package_id.name
                ),
            ));
        }
        self.packages.get(package_id).ok_or_else(|| {
            NodeCompatError::new(
                "ERR_OGMA_PACKAGE_GRAPH",
                "authorized package index is internally inconsistent",
            )
        })
    }

    fn validate_root_links(&self) -> Result<(), NodeCompatError> {
        for link in package_link_paths(self.filesystem.as_ref(), &self.node_modules, true)? {
            let target = canonical_package_link(self.filesystem.as_ref(), &link, &self.store_root)?;
            let package_id = self.package_by_root.get(&target).ok_or_else(|| {
                NodeCompatError::new(
                    "ERR_OGMA_PACKAGE_GRAPH",
                    format!(
                        "root package link {} targets a package outside the host-authorized graph",
                        link.display()
                    ),
                )
            })?;
            if !self.root_dependencies.contains(package_id) {
                return Err(NodeCompatError::new(
                    "ERR_OGMA_PACKAGE_GRAPH",
                    format!(
                        "root package link {} exposes transitive-only package {}",
                        link.display(),
                        package_id.name
                    ),
                ));
            }
            if !package_link_name_matches(&link, &package_id.name) {
                return Err(NodeCompatError::new(
                    "ERR_OGMA_PACKAGE_GRAPH",
                    format!(
                        "root package link {} does not match authorized package name {}",
                        link.display(),
                        package_id.name
                    ),
                ));
            }
        }
        Ok(())
    }

    fn validate_nested_links(&self) -> Result<(), NodeCompatError> {
        let mut packages: Vec<_> = self.packages.values().collect();
        packages.sort_by(|left, right| {
            left.manifest
                .id
                .name
                .cmp(&right.manifest.id.name)
                .then_with(|| left.manifest.id.version.cmp(&right.manifest.id.version))
        });
        for package in packages {
            // pnpm's isolated layout puts an instance at
            // .pnpm/<package-id>/node_modules/<package>. Its dependencies are
            // sibling links in that same node_modules directory, not in
            // <package>/node_modules.
            let dependencies = pnpm_node_modules_directory(package).ok_or_else(|| {
                NodeCompatError::new(
                    "ERR_OGMA_PACKAGE_GRAPH",
                    "authorized pnpm package root has no containing node_modules directory",
                )
            })?;
            let metadata = self
                .filesystem
                .symlink_metadata(dependencies)
                .map_err(|error| {
                    NodeCompatError::new(
                        "ERR_OGMA_PACKAGE_GRAPH",
                        format!(
                            "cannot inspect pnpm package node_modules {}: {error}",
                            dependencies.display()
                        ),
                    )
                })?;
            if metadata.is_symlink || !metadata.is_dir {
                return Err(NodeCompatError::new(
                    "ERR_OGMA_PACKAGE_GRAPH",
                    format!(
                        "{} is not a real pnpm package node_modules directory",
                        dependencies.display()
                    ),
                ));
            }
            for link in package_link_paths(self.filesystem.as_ref(), dependencies, false)? {
                // Package instances themselves are real directories in the
                // virtual-store node_modules folder; only dependency entries
                // are symlinks that need graph validation.
                if self.package_by_root.contains_key(&link) {
                    continue;
                }
                let target =
                    canonical_package_link(self.filesystem.as_ref(), &link, &self.store_root)?;
                let package_id = self.package_by_root.get(&target).ok_or_else(|| {
                    NodeCompatError::new(
                        "ERR_OGMA_PACKAGE_GRAPH",
                        format!(
                            "nested link {} targets a package outside the authorized graph",
                            link.display()
                        ),
                    )
                })?;
                if !package_link_name_matches(&link, &package_id.name) {
                    return Err(NodeCompatError::new(
                        "ERR_OGMA_PACKAGE_GRAPH",
                        format!(
                            "nested link {} does not match authorized package name {}",
                            link.display(),
                            package_id.name
                        ),
                    ));
                }
            }
        }
        Ok(())
    }
}

fn pnpm_node_modules_directory(package: &PackageEntry) -> Option<&Path> {
    let parent = package.root.parent()?;
    if package.manifest.id.name.starts_with('@') {
        // Scoped packages live at node_modules/@scope/name; their isolated
        // dependency links live beside @scope, one level above the package.
        parent.parent()
    } else {
        Some(parent)
    }
}

fn locate_store_package(
    filesystem: &dyn PackageFileSystem,
    store_root: &Path,
    package: &PackageId,
) -> Result<PathBuf, NodeCompatError> {
    let encoded = package.name.replace('/', "+");
    let prefix = format!("{encoded}@{}", package.version);
    let mut entries = filesystem.read_dir(store_root).map_err(|error| {
        NodeCompatError::new(
            "ERR_OGMA_PACKAGE_GRAPH",
            format!("cannot enumerate pnpm virtual store: {error}"),
        )
    })?;
    entries.sort();
    let mut matches = Vec::new();
    for entry in entries {
        let name = entry
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or_default();
        if !name.starts_with(&prefix) {
            continue;
        }
        let store_package = entry.join("node_modules").join(&package.name);
        let metadata = match filesystem.symlink_metadata(&store_package) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(NodeCompatError::new(
                    "ERR_OGMA_PACKAGE_GRAPH",
                    format!(
                        "cannot inspect package store entry {}: {error}",
                        store_package.display()
                    ),
                ));
            }
        };
        if metadata.is_symlink || !metadata.is_dir {
            continue;
        }
        let root = filesystem.canonicalize(&store_package).map_err(|error| {
            NodeCompatError::new(
                "ERR_OGMA_PACKAGE_GRAPH",
                format!("cannot canonicalize package {}: {error}", package.name),
            )
        })?;
        if !root.starts_with(store_root) {
            return Err(NodeCompatError::new(
                "ERR_OGMA_PACKAGE_GRAPH",
                "package store entry resolves outside node_modules/.pnpm",
            ));
        }
        let manifest = read_manifest(filesystem, &root)?;
        if manifest.id == *package {
            matches.push(root);
        }
    }
    match matches.len() {
        0 => Err(NodeCompatError::new(
            "ERR_MODULE_NOT_FOUND",
            format!(
                "authorized package {}@{} is absent from the pnpm virtual store",
                package.name, package.version
            ),
        )),
        1 => Ok(matches.remove(0)),
        _ => Err(NodeCompatError::new(
            "ERR_OGMA_PACKAGE_GRAPH",
            format!(
                "multiple virtual-store entries match {}@{}",
                package.name, package.version
            ),
        )),
    }
}

fn canonical_package_link(
    filesystem: &dyn PackageFileSystem,
    link: &Path,
    store_root: &Path,
) -> Result<PathBuf, NodeCompatError> {
    let metadata = filesystem.symlink_metadata(link).map_err(|error| {
        let code = if error.kind() == io::ErrorKind::NotFound {
            "ERR_MODULE_NOT_FOUND"
        } else {
            "ERR_OGMA_PACKAGE_GRAPH"
        };
        NodeCompatError::new(
            code,
            format!("package link {} is unavailable: {error}", link.display()),
        )
    })?;
    if !metadata.is_symlink {
        return Err(NodeCompatError::new(
            "ERR_OGMA_PACKAGE_GRAPH",
            format!(
                "{} is not an isolated-linker package symlink",
                link.display()
            ),
        ));
    }
    let target = filesystem.canonicalize(link).map_err(|error| {
        NodeCompatError::new(
            "ERR_OGMA_PACKAGE_GRAPH",
            format!("broken or cyclic package link {}: {error}", link.display()),
        )
    })?;
    if !target.starts_with(store_root) {
        return Err(NodeCompatError::new(
            "ERR_OGMA_PACKAGE_GRAPH",
            format!(
                "package link {} escapes the authorized pnpm virtual store",
                link.display()
            ),
        ));
    }
    let target_metadata = filesystem.metadata(&target).map_err(|error| {
        NodeCompatError::new(
            "ERR_OGMA_PACKAGE_GRAPH",
            format!(
                "cannot inspect package link target {}: {error}",
                target.display()
            ),
        )
    })?;
    if !target_metadata.is_dir {
        return Err(NodeCompatError::new(
            "ERR_OGMA_PACKAGE_GRAPH",
            format!(
                "package link {} does not target a directory",
                link.display()
            ),
        ));
    }
    Ok(target)
}

fn package_link_name_matches(link: &Path, package_name: &str) -> bool {
    let parts: Vec<_> = package_name.split('/').collect();
    match parts.as_slice() {
        [name] => link.file_name().and_then(|value| value.to_str()) == Some(*name),
        [scope, name] => {
            link.file_name().and_then(|value| value.to_str()) == Some(*name)
                && link
                    .parent()
                    .and_then(Path::file_name)
                    .and_then(|value| value.to_str())
                    == Some(*scope)
        }
        _ => false,
    }
}

fn package_link_paths(
    filesystem: &dyn PackageFileSystem,
    node_modules: &Path,
    is_project_root: bool,
) -> Result<Vec<PathBuf>, NodeCompatError> {
    let mut result = Vec::new();
    let mut entries = filesystem.read_dir(node_modules).map_err(|error| {
        NodeCompatError::new(
            "ERR_OGMA_PACKAGE_GRAPH",
            format!(
                "cannot enumerate node_modules {}: {error}",
                node_modules.display()
            ),
        )
    })?;
    entries.sort();
    for path in entries {
        let name = path
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or_default();
        if is_project_root && name == ".pnpm" {
            // The project virtual store was already checked as a real directory
            // before package discovery.
            continue;
        }
        let metadata = filesystem.symlink_metadata(&path).map_err(|error| {
            NodeCompatError::new(
                "ERR_OGMA_PACKAGE_GRAPH",
                format!("cannot inspect {}: {error}", path.display()),
            )
        })?;
        if name == ".bin" {
            if !metadata.is_dir || metadata.is_symlink {
                return Err(NodeCompatError::new(
                    "ERR_OGMA_PACKAGE_GRAPH",
                    format!("{} must be a real pnpm bin directory", path.display()),
                ));
            }
            continue;
        }
        if is_project_root
            && matches!(name, ".modules.yaml" | ".pnpm-workspace-state-v1.json")
        {
            if metadata.is_file && !metadata.is_symlink {
                continue;
            }
            return Err(NodeCompatError::new(
                "ERR_OGMA_PACKAGE_GRAPH",
                format!(
                    "pnpm metadata entry {} must be a regular file, not a symlink or directory",
                    path.display()
                ),
            ));
        }
        if name.starts_with('@') && metadata.is_dir && !metadata.is_symlink {
            let mut scoped_entries = filesystem.read_dir(&path).map_err(|error| {
                NodeCompatError::new(
                    "ERR_OGMA_PACKAGE_GRAPH",
                    format!("cannot inspect scope {}: {error}", path.display()),
                )
            })?;
            scoped_entries.sort();
            result.extend(scoped_entries);
        } else {
            result.push(path);
        }
    }
    result.sort();
    Ok(result)
}

fn read_manifest(
    filesystem: &dyn PackageFileSystem,
    root: &Path,
) -> Result<PackageManifest, NodeCompatError> {
    let manifest_path = root.join("package.json");
    let canonical_manifest = filesystem.canonicalize(&manifest_path).map_err(|error| {
        NodeCompatError::new(
            "ERR_INVALID_PACKAGE_CONFIG",
            format!("cannot resolve {}: {error}", manifest_path.display()),
        )
    })?;
    if !canonical_manifest.starts_with(root) {
        return Err(NodeCompatError::new(
            "ERR_OGMA_PACKAGE_GRAPH",
            "package.json resolves outside its package root",
        ));
    }
    let source = filesystem
        .read_to_string(&canonical_manifest)
        .map_err(|error| {
            NodeCompatError::new(
                "ERR_INVALID_PACKAGE_CONFIG",
                format!("cannot read {}: {error}", manifest_path.display()),
            )
        })?;
    let value: OrderedJson = serde_json::from_str(&source).map_err(|error| {
        NodeCompatError::new(
            "ERR_INVALID_PACKAGE_CONFIG",
            format!("invalid package.json {}: {error}", manifest_path.display()),
        )
    })?;
    let object = value.as_object().ok_or_else(|| {
        NodeCompatError::new(
            "ERR_INVALID_PACKAGE_CONFIG",
            "package.json root must be an object",
        )
    })?;
    let name = object
        .iter()
        .find(|(key, _)| key == "name")
        .and_then(|(_, value)| value.as_str())
        .ok_or_else(|| {
            NodeCompatError::new(
                "ERR_INVALID_PACKAGE_CONFIG",
                "package.json requires a string name",
            )
        })?;
    let version = object
        .iter()
        .find(|(key, _)| key == "version")
        .and_then(|(_, value)| value.as_str())
        .ok_or_else(|| {
            NodeCompatError::new(
                "ERR_INVALID_PACKAGE_CONFIG",
                "package.json requires a string version",
            )
        })?;
    let id = PackageId::new(name, version)?;
    let package_type = match object
        .iter()
        .find(|(key, _)| key == "type")
        .map(|(_, value)| value)
    {
        None => PackageType::CommonJs,
        Some(value) if value.as_str() == Some("commonjs") => PackageType::CommonJs,
        Some(value) if value.as_str() == Some("module") => PackageType::EcmaScript,
        Some(_) => {
            return Err(NodeCompatError::new(
                "ERR_INVALID_PACKAGE_CONFIG",
                format!("package {} has an unsupported package type", id.name),
            ));
        }
    };
    let main = optional_string(object, "main")?;
    let exports = object
        .iter()
        .find(|(key, _)| key == "exports")
        .map(|(_, value)| value.clone());
    let imports = object
        .iter()
        .find(|(key, _)| key == "imports")
        .map(|(_, value)| value.clone());
    Ok(PackageManifest {
        id,
        package_type,
        main,
        exports,
        imports,
    })
}

fn optional_string(
    object: &[(String, OrderedJson)],
    name: &str,
) -> Result<Option<String>, NodeCompatError> {
    match object
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value)
    {
        None => Ok(None),
        Some(value) => value.as_str().map(str::to_owned).map(Some).ok_or_else(|| {
            NodeCompatError::new(
                "ERR_INVALID_PACKAGE_CONFIG",
                format!("package.json field {name} must be a string"),
            )
        }),
    }
}

fn validate_package_name(name: &str) -> Result<(), NodeCompatError> {
    let parts: Vec<_> = name.split('/').collect();
    let valid = if name.starts_with('@') {
        parts.len() == 2
            && parts[0].len() > 1
            && !parts[1].is_empty()
            && parts.iter().all(|part| {
                *part != "."
                    && *part != ".."
                    && !part.contains('\\')
                    && !part.contains('\0')
                    && !part.chars().any(char::is_whitespace)
            })
    } else {
        parts.len() == 1
            && !name.is_empty()
            && name != "."
            && name != ".."
            && !name.contains('\\')
            && !name.contains('\0')
            && !name.chars().any(char::is_whitespace)
    };
    if !valid {
        return Err(NodeCompatError::new(
            "ERR_INVALID_MODULE_SPECIFIER",
            format!("invalid package name {name:?}"),
        ));
    }
    Ok(())
}

#[derive(Clone, Debug)]
pub(crate) enum OrderedJson {
    Null,
    Bool,
    Number,
    String(String),
    Array,
    Object(Vec<(String, OrderedJson)>),
}

impl OrderedJson {
    pub(crate) fn as_object(&self) -> Option<&[(String, OrderedJson)]> {
        match self {
            Self::Object(entries) => Some(entries),
            _ => None,
        }
    }

    pub(crate) fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(value) => Some(value),
            _ => None,
        }
    }
}

struct OrderedJsonVisitor;

impl<'de> Visitor<'de> for OrderedJsonVisitor {
    type Value = OrderedJson;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a JSON value")
    }

    fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
        Ok(OrderedJson::Null)
    }

    fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
        Ok(OrderedJson::Null)
    }

    fn visit_bool<E: serde::de::Error>(self, _value: bool) -> Result<Self::Value, E> {
        Ok(OrderedJson::Bool)
    }

    fn visit_i64<E: serde::de::Error>(self, _value: i64) -> Result<Self::Value, E> {
        Ok(OrderedJson::Number)
    }

    fn visit_u64<E: serde::de::Error>(self, _value: u64) -> Result<Self::Value, E> {
        Ok(OrderedJson::Number)
    }

    fn visit_f64<E: serde::de::Error>(self, _value: f64) -> Result<Self::Value, E> {
        Ok(OrderedJson::Number)
    }

    fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
        Ok(OrderedJson::String(value.to_owned()))
    }

    fn visit_string<E: serde::de::Error>(self, value: String) -> Result<Self::Value, E> {
        Ok(OrderedJson::String(value))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut sequence: A) -> Result<Self::Value, A::Error> {
        while sequence.next_element::<IgnoredAny>()?.is_some() {}
        Ok(OrderedJson::Array)
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut entries: Vec<(String, OrderedJson)> = Vec::new();
        while let Some((key, value)) = map.next_entry::<String, OrderedJson>()? {
            if let Some((_, existing)) = entries.iter_mut().find(|(existing, _)| existing == &key) {
                // Match JSON.parse: a duplicate key replaces its value without
                // changing the key's original insertion position.
                *existing = value;
            } else {
                entries.push((key, value));
            }
        }
        Ok(OrderedJson::Object(entries))
    }
}

impl<'de> Deserialize<'de> for OrderedJson {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(OrderedJsonVisitor)
    }
}

fn canonical_file(
    filesystem: &dyn PackageFileSystem,
    path: PathBuf,
    allowed_root: &Path,
    missing_code: &'static str,
) -> Result<PathBuf, NodeCompatError> {
    let canonical = filesystem.canonicalize(&path).map_err(|error| {
        NodeCompatError::new(
            missing_code,
            format!("cannot resolve module {}: {error}", path.display()),
        )
    })?;
    if !canonical.starts_with(allowed_root) {
        return Err(NodeCompatError::new(
            "ERR_INVALID_PACKAGE_TARGET",
            format!(
                "module {} resolves outside its authorized package root",
                path.display()
            ),
        ));
    }
    let metadata = filesystem.metadata(&canonical).map_err(|error| {
        NodeCompatError::new(
            missing_code,
            format!("cannot inspect module {}: {error}", canonical.display()),
        )
    })?;
    if !metadata.is_file {
        return Err(NodeCompatError::new(
            missing_code,
            format!("module {} is not a regular file", canonical.display()),
        ));
    }
    Ok(canonical)
}

#[cfg(test)]
mod tests {
    use super::OrderedJson;

    #[test]
    fn package_json_objects_preserve_source_key_order() {
        let value: OrderedJson = serde_json::from_str(
            r#"{"exports":{"node":"./node.js","import":"./import.js","default":"./default.js"}}"#,
        )
        .expect("valid ordered JSON");
        let exports = value
            .as_object()
            .expect("root object")
            .iter()
            .find(|(key, _)| key == "exports")
            .expect("exports field")
            .1
            .as_object()
            .expect("exports object");
        assert_eq!(
            exports
                .iter()
                .map(|(key, _)| key.as_str())
                .collect::<Vec<_>>(),
            vec!["node", "import", "default"]
        );
    }

    #[test]
    fn package_json_duplicate_keys_keep_first_position_and_last_value() {
        let value: OrderedJson = serde_json::from_str(
            r#"{"exports":{"node":"./first.js","import":"./import.js","node":"./last.js"}}"#,
        )
        .expect("duplicate object keys follow JSON.parse semantics");
        let exports = value
            .as_object()
            .expect("root object")
            .iter()
            .find(|(key, _)| key == "exports")
            .expect("exports field")
            .1
            .as_object()
            .expect("exports object");
        assert_eq!(
            exports
                .iter()
                .map(|(key, _)| key.as_str())
                .collect::<Vec<_>>(),
            vec!["node", "import"]
        );
        assert_eq!(
            exports[0].1.as_str(),
            Some("./last.js"),
            "last duplicate value wins without moving the key"
        );
    }
}
