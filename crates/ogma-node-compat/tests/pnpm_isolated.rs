//! Integration checks against the pinned pnpm isolated-linker package fixture.
use ogma_node_compat::{
    AuthorizedPackage, ModuleFormat, NodePackageResolver, PackageGraph, ResolutionMode,
    ResolverConfig, StdPackageFileSystem,
};
use std::path::PathBuf;

#[test]
fn resolves_the_materialized_pnpm_isolated_debug_and_esm_dependency_graph() {
    let Some(node_modules) = std::env::var_os("OGMA_PNPM_FIXTURE_NODE_MODULES") else {
        // The deterministic unit tests use synthetic trees. CI sets this variable
        // after installing the pinned external package corpus.
        return;
    };
    let node_modules = PathBuf::from(node_modules);
    let authorized = [
        AuthorizedPackage::root("debug", "4.4.3").expect("debug authorization"),
        AuthorizedPackage::transitive("ms", "2.1.3").expect("ms authorization"),
        AuthorizedPackage::root("jolt-physics", "1.1.2").expect("jolt-physics authorization"),
        AuthorizedPackage::root("strip-ansi", "7.1.0").expect("strip-ansi authorization"),
        AuthorizedPackage::transitive("ansi-regex", "6.2.2").expect("ansi-regex authorization"),
    ];
    let graph = PackageGraph::from_pnpm(Box::new(StdPackageFileSystem), &node_modules, authorized)
        .expect("pnpm virtual store and symlink graph");
    let resolver = NodePackageResolver::new(graph, ResolverConfig::default())
        .expect("default Node resolver profile");
    let entry = node_modules
        .parent()
        .expect("fixture project root")
        .join("entry.cjs");

    let debug = resolver
        .resolve(&entry, "debug", ResolutionMode::Require)
        .expect("debug CommonJS package");
    assert_eq!(debug.format(), ModuleFormat::CommonJs);
    assert_eq!(
        debug.package().map(|package| package.version.as_str()),
        Some("4.4.3")
    );
    let debug_filename = debug.filename().expect("debug entry filename");

    let ms = resolver
        .resolve(debug_filename, "ms", ResolutionMode::Require)
        .expect("debug transitive dependency");
    assert_eq!(ms.format(), ModuleFormat::CommonJs);
    assert_eq!(
        ms.package().map(|package| package.version.as_str()),
        Some("2.1.3")
    );

    let optional = resolver
        .resolve(debug_filename, "supports-color", ResolutionMode::Require)
        .expect_err("optional supports-color is intentionally absent");
    assert_eq!(optional.code(), "ERR_MODULE_NOT_FOUND");

    let strip_ansi = resolver
        .resolve(&entry, "strip-ansi", ResolutionMode::Import)
        .expect("strip-ansi ESM package");
    assert_eq!(strip_ansi.format(), ModuleFormat::EcmaScript);
    assert_eq!(
        strip_ansi.package().map(|package| package.version.as_str()),
        Some("7.1.0")
    );
    let strip_filename = strip_ansi.filename().expect("strip-ansi filename");

    let ansi_regex = resolver
        .resolve(strip_filename, "ansi-regex", ResolutionMode::Import)
        .expect("strip-ansi transitive dependency");
    assert_eq!(ansi_regex.format(), ModuleFormat::EcmaScript);
    assert_eq!(
        ansi_regex.package().map(|package| package.version.as_str()),
        Some("6.2.2")
    );

    for (specifier, expected_filename) in [
        ("jolt-physics/wasm-compat", "jolt-physics.wasm-compat.js"),
        ("jolt-physics/wasm", "jolt-physics.wasm.js"),
    ] {
        let resolved = resolver
            .resolve(&entry, specifier, ResolutionMode::Import)
            .unwrap_or_else(|error| panic!("{specifier} ESM package export: {error}"));
        assert_eq!(resolved.format(), ModuleFormat::EcmaScript);
        assert_eq!(
            resolved.package().map(|package| package.version.as_str()),
            Some("1.1.2")
        );
        assert_eq!(
            resolved
                .filename()
                .and_then(|filename| filename.file_name())
                .and_then(|filename| filename.to_str()),
            Some(expected_filename)
        );
    }
}
