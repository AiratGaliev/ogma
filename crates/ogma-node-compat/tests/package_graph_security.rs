//! Unix-only adversarial tests for the pnpm isolated package graph boundary.
#![cfg(unix)]

use ogma_node_compat::{
    AuthorizedPackage, NodePackageResolver, PackageGraph, ResolutionMode, ResolverConfig,
    StdPackageFileSystem,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(unix)]
fn fixture_root(label: &str) -> PathBuf {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    std::env::temp_dir().join(format!("ogma-pnpm-{label}-{nonce}"))
}

#[cfg(unix)]
fn add_store_package(root: &Path, name: &str, version: &str) -> PathBuf {
    let node_modules = root.join("node_modules");
    let encoded = name.replace('/', "+");
    let package_root = node_modules
        .join(".pnpm")
        .join(format!("{encoded}@{version}"))
        .join("node_modules")
        .join(name);
    fs::create_dir_all(&package_root).expect("package root");
    fs::write(
        package_root.join("package.json"),
        format!(r#"{{"name":"{name}","version":"{version}"}}"#),
    )
    .expect("package manifest");
    fs::write(package_root.join("index.js"), "module.exports = {};").expect("package entry");
    package_root
}

#[cfg(unix)]
fn add_root_link(node_modules: &Path, name: &str, target: &Path) {
    use std::os::unix::fs::symlink;
    let link = node_modules.join(name);
    if let Some(parent) = link.parent() {
        fs::create_dir_all(parent).expect("root link parent");
    }
    symlink(target, link).expect("root package symlink");
}

#[cfg(unix)]
#[test]
fn resolves_transitive_dependencies_of_scoped_packages_from_the_virtual_store_root() {
    use std::os::unix::fs::symlink;

    let root = fixture_root("scoped-dependency");
    let node_modules = root.join("node_modules");
    fs::create_dir_all(node_modules.join(".pnpm")).expect("virtual store");
    let parent = add_store_package(&root, "@scope/parent", "1.0.0");
    let dependency = add_store_package(&root, "dependency", "2.0.0");
    let package_node_modules = parent
        .parent()
        .and_then(Path::parent)
        .expect("scoped package node_modules");
    symlink(&dependency, package_node_modules.join("dependency"))
        .expect("scoped package dependency link");
    add_root_link(&node_modules, "@scope/parent", &parent);

    let referrer = parent.join("entry.cjs");
    fs::write(&referrer, "").expect("scoped package referrer");
    let graph = PackageGraph::from_pnpm(
        Box::new(StdPackageFileSystem),
        &node_modules,
        [
            AuthorizedPackage::root("@scope/parent", "1.0.0")
                .expect("scoped parent authorization"),
            AuthorizedPackage::transitive("dependency", "2.0.0")
                .expect("dependency authorization"),
        ],
    )
    .expect("scoped pnpm graph");
    let resolver =
        NodePackageResolver::new(graph, ResolverConfig::default()).expect("Node resolver");
    let resolved = resolver
        .resolve(&referrer, "dependency", ResolutionMode::Require)
        .expect("scoped package transitive dependency");
    assert_eq!(
        resolved.package().map(|package| package.name.as_str()),
        Some("dependency")
    );
    fs::remove_dir_all(root).expect("cleanup");
}

#[cfg(unix)]
#[test]
fn rejects_root_package_symlinks_that_escape_the_virtual_store() {
    use std::os::unix::fs::symlink;

    let root = fixture_root("root-escape");
    let node_modules = root.join("node_modules");
    fs::create_dir_all(node_modules.join(".pnpm")).expect("virtual store");
    let _authorized = add_store_package(&root, "allowed", "1.0.0");
    let external = root.join("outside");
    fs::create_dir_all(&external).expect("external directory");
    fs::write(
        external.join("package.json"),
        r#"{"name":"allowed","version":"1.0.0"}"#,
    )
    .expect("external manifest");
    symlink(&external, node_modules.join("allowed")).expect("escaping symlink");

    let error = PackageGraph::from_pnpm(
        Box::new(StdPackageFileSystem),
        &node_modules,
        [AuthorizedPackage::root("allowed", "1.0.0").expect("authorization")],
    )
    .expect_err("root symlink must not escape .pnpm");
    assert_eq!(error.code(), "ERR_OGMA_PACKAGE_GRAPH");
    fs::remove_dir_all(root).expect("cleanup");
}

#[cfg(unix)]
#[test]
fn rejects_nested_links_to_packages_outside_the_host_authorized_graph() {
    use std::os::unix::fs::symlink;

    let root = fixture_root("nested-unauthorized");
    let node_modules = root.join("node_modules");
    fs::create_dir_all(node_modules.join(".pnpm")).expect("virtual store");
    let parent = add_store_package(&root, "parent", "1.0.0");
    let unknown = add_store_package(&root, "unknown", "1.0.0");
    let package_node_modules = parent.parent().expect("pnpm package node_modules");
    symlink(&unknown, package_node_modules.join("unknown")).expect("nested symlink");
    add_root_link(&node_modules, "parent", &parent);

    let error = PackageGraph::from_pnpm(
        Box::new(StdPackageFileSystem),
        &node_modules,
        [AuthorizedPackage::root("parent", "1.0.0").expect("authorization")],
    )
    .expect_err("unknown package link must be rejected");
    assert_eq!(error.code(), "ERR_OGMA_PACKAGE_GRAPH");
    fs::remove_dir_all(root).expect("cleanup");
}

#[cfg(unix)]
#[test]
fn rejects_nested_symlink_names_that_do_not_match_the_authorized_target() {
    use std::os::unix::fs::symlink;

    let root = fixture_root("nested-name-mismatch");
    let node_modules = root.join("node_modules");
    fs::create_dir_all(node_modules.join(".pnpm")).expect("virtual store");
    let parent = add_store_package(&root, "parent", "1.0.0");
    let target = add_store_package(&root, "target", "1.0.0");
    let package_node_modules = parent.parent().expect("pnpm package node_modules");
    symlink(&target, package_node_modules.join("alias")).expect("mismatched package symlink");
    add_root_link(&node_modules, "parent", &parent);

    let error = PackageGraph::from_pnpm(
        Box::new(StdPackageFileSystem),
        &node_modules,
        [
            AuthorizedPackage::root("parent", "1.0.0").expect("parent authorization"),
            AuthorizedPackage::transitive("target", "1.0.0").expect("target authorization"),
        ],
    )
    .expect_err("package alias must be rejected unless explicitly authorized");
    assert_eq!(error.code(), "ERR_OGMA_PACKAGE_GRAPH");
    fs::remove_dir_all(root).expect("cleanup");
}

#[cfg(unix)]
#[test]
fn rejects_broken_nested_package_links() {
    use std::os::unix::fs::symlink;

    let root = fixture_root("nested-broken");
    let node_modules = root.join("node_modules");
    fs::create_dir_all(node_modules.join(".pnpm")).expect("virtual store");
    let parent = add_store_package(&root, "parent", "1.0.0");
    let package_node_modules = parent.parent().expect("pnpm package node_modules");
    symlink(
        root.join("does-not-exist"),
        package_node_modules.join("broken"),
    )
    .expect("broken symlink");
    add_root_link(&node_modules, "parent", &parent);

    let error = PackageGraph::from_pnpm(
        Box::new(StdPackageFileSystem),
        &node_modules,
        [AuthorizedPackage::root("parent", "1.0.0").expect("authorization")],
    )
    .expect_err("broken nested link must be rejected");
    assert_eq!(error.code(), "ERR_OGMA_PACKAGE_GRAPH");
    fs::remove_dir_all(root).expect("cleanup");
}

#[cfg(unix)]
#[test]
fn rejects_cyclic_nested_package_links() {
    use std::os::unix::fs::symlink;

    let root = fixture_root("nested-cycle");
    let node_modules = root.join("node_modules");
    fs::create_dir_all(node_modules.join(".pnpm")).expect("virtual store");
    let parent = add_store_package(&root, "parent", "1.0.0");
    let nested = parent.parent().expect("pnpm package node_modules");
    symlink("cycle", nested.join("cycle")).expect("self-referential symlink");
    add_root_link(&node_modules, "parent", &parent);

    let error = PackageGraph::from_pnpm(
        Box::new(StdPackageFileSystem),
        &node_modules,
        [AuthorizedPackage::root("parent", "1.0.0").expect("authorization")],
    )
    .expect_err("cyclic nested link must be rejected");
    assert_eq!(error.code(), "ERR_OGMA_PACKAGE_GRAPH");
    fs::remove_dir_all(root).expect("cleanup");
}
