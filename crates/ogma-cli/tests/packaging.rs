//! Integration tests for package dependency planning through the public CLI.

#[cfg(feature = "cranelift-candidate")]
use ogma_compiler::{compile, compile_to_bytecode};
#[cfg(feature = "cranelift-candidate")]
use ogma_core_ir::Source;
#[cfg(feature = "cranelift-candidate")]
use ogma_cranelift_candidate::{NativeFunctionEligibility, assess_function};
#[cfg(feature = "cranelift-candidate")]
use ogma_frontend::{ParseGoal, ParseMode, ParseRequestOptions, SourceFile, parse_typescript};
use ogma_packaging::{
    ApplicationArtifactReference, ApplicationManifest, PnpmLockfile, PnpmPlanOptions,
};
#[cfg(feature = "cranelift-candidate")]
use oxc_allocator::Allocator;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_TEMP: AtomicU64 = AtomicU64::new(1);

#[cfg(feature = "cranelift-candidate")]
fn pinned_brick_breaker_lifecycle_marker(native_dispatches: u64) -> String {
    format!(
        "OGM62_PINNED_BRICK_BREAKER_NATIVE_HOST_LIFECYCLE_OK game=BrickBreakerGame phases=initialize,ready_update,playing_update,shutdown host_calls=11 native_leaf=brickBreakerPaddleRawVelocity native_dispatches={native_dispatches}"
    )
}

#[cfg(feature = "cranelift-candidate")]
#[test]
fn pinned_brick_breaker_lifecycle_marker_reports_native_dispatch_count() {
    let marker = pinned_brick_breaker_lifecycle_marker(17);
    assert!(marker.contains("game=BrickBreakerGame"));
    assert!(marker.contains("phases=initialize,ready_update,playing_update,shutdown"));
    assert!(marker.contains("host_calls=11"));
    assert!(marker.ends_with("native_dispatches=17"));
}

struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new() -> Self {
        let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("ogma-packaging-cli-{}-{id}", std::process::id()));
        fs::create_dir_all(&path).expect("create temp directory");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn copy_node_modules_tree(source: &Path, destination: &Path) -> std::io::Result<()> {
    fs::create_dir_all(destination)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let source_path = entry.path();
        let destination_path = destination.join(entry.file_name());
        let file_type = entry.file_type()?;
        if file_type.is_symlink() {
            let link_target = fs::read_link(&source_path)?;
            let target_metadata = fs::metadata(&source_path)?;
            #[cfg(unix)]
            std::os::unix::fs::symlink(&link_target, &destination_path)?;
            #[cfg(windows)]
            if target_metadata.is_dir() {
                std::os::windows::fs::symlink_dir(&link_target, &destination_path)?;
            } else {
                std::os::windows::fs::symlink_file(&link_target, &destination_path)?;
            }
            let _ = target_metadata;
        } else if file_type.is_dir() {
            copy_node_modules_tree(&source_path, &destination_path)?;
        } else if file_type.is_file() {
            fs::copy(&source_path, &destination_path)?;
        } else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("unsupported node_modules entry {}", source_path.display()),
            ));
        }
    }
    Ok(())
}

fn run_cli(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_ogma"))
        .args(args)
        .output()
        .expect("run Ogma CLI")
}

#[cfg(not(feature = "cranelift-candidate"))]
#[test]
fn hybrid_candidate_requires_explicit_native_aot_cli_feature() {
    let output = run_cli(&["build", "--profile", "hybrid-candidate"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains(
            "hybrid-candidate requires an ogma-cli build with --features cranelift-candidate"
        ),
        "unexpected portable-only CLI response: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn collect_bundle_files(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn visit(root: &Path, directory: &Path, files: &mut BTreeMap<PathBuf, Vec<u8>>) {
        let mut entries = fs::read_dir(directory)
            .expect("read bundle directory")
            .map(|entry| entry.expect("read bundle entry").path())
            .collect::<Vec<_>>();
        entries.sort();
        for path in entries {
            let metadata = fs::symlink_metadata(&path).expect("inspect bundle entry");
            assert!(
                !metadata.file_type().is_symlink(),
                "bundle unexpectedly contains symlink {path:?}"
            );
            if metadata.is_dir() {
                visit(root, &path, files);
            } else {
                files.insert(
                    path.strip_prefix(root)
                        .expect("bundle file stays under root")
                        .to_path_buf(),
                    fs::read(path).expect("read bundle file"),
                );
            }
        }
    }

    let mut files = BTreeMap::new();
    visit(root, root, &mut files);
    files
}

#[test]
fn deps_plan_reads_real_pnpm_v12_fixture_and_writes_a_deterministic_manifest() {
    let directory = TestDirectory::new();
    let package_json = directory.path().join("package.json");
    let lockfile = directory.path().join("pnpm-lock.yaml");
    let plan_path = directory.path().join("build-plan.json");

    fs::write(
        &package_json,
        include_str!("../../../tests/node-compat/pnpm-fixture/package.json"),
    )
    .expect("write package.json");
    fs::write(
        &lockfile,
        include_str!("../../../tests/node-compat/pnpm-fixture/pnpm-lock.yaml"),
    )
    .expect("write pnpm lockfile");

    let args = [
        "deps",
        "plan",
        "--package-json",
        package_json.to_str().expect("package path"),
        "--lockfile",
        lockfile.to_str().expect("lockfile path"),
        "--target",
        env!("OGMA_CLI_TARGET_TRIPLE"),
    ];
    let output = run_cli(&args);
    assert!(
        output.status.success(),
        "deps plan failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let plan: Value = serde_json::from_slice(&output.stdout).expect("dependency plan JSON");
    assert_eq!(plan["format"], "ogma.pnpm-build-plan");
    assert_eq!(plan["lockfile_version"], "9.0");
    assert_eq!(plan["pnpm_version"], "12.18.0");
    assert!(plan["pnpm_boot_document_sha256"].as_str().is_some());
    assert_eq!(plan["roots"].as_array().map(Vec::len), Some(3));
    assert_eq!(plan["packages"].as_array().map(Vec::len), Some(5));
    assert_eq!(plan["edges"].as_array().map(Vec::len), Some(5));

    let repeated = run_cli(&args);
    assert!(repeated.status.success());
    assert_eq!(
        output.stdout, repeated.stdout,
        "plan output must be deterministic"
    );

    let mut write_args = args.to_vec();
    write_args.extend(["--output", plan_path.to_str().expect("plan path")]);
    let written = run_cli(&write_args);
    assert!(
        written.status.success(),
        "writing plan failed: {}",
        String::from_utf8_lossy(&written.stderr)
    );
    let summary: Value = serde_json::from_slice(&written.stdout).expect("write summary JSON");
    assert_eq!(summary["command"], "deps plan");
    assert_eq!(summary["packages"], 5);
    let persisted: Value =
        serde_json::from_slice(&fs::read(&plan_path).expect("read written plan"))
            .expect("persisted plan JSON");
    assert_eq!(plan, persisted);
}

#[test]
fn deps_plan_requires_an_explicit_target_and_rejects_unknown_options() {
    let missing_target = run_cli(&["deps", "plan"]);
    assert_eq!(missing_target.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&missing_target.stderr).contains("--target"));

    let unknown = run_cli(&["deps", "plan", "--unknown", "value"]);
    assert_eq!(unknown.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&unknown.stderr).contains("unknown deps plan option"));
}

#[test]
fn deps_plan_composes_pnpm_runtime_profile_and_host_module_closure() {
    let directory = TestDirectory::new();
    let package_json = directory.path().join("package.json");
    let lockfile = directory.path().join("pnpm-lock.yaml");
    let profile_report = directory.path().join("runtime-profile.json");
    let module_graph = directory.path().join("module-graph.json");

    fs::write(
        &package_json,
        include_str!("../../../tests/node-compat/pnpm-fixture/package.json"),
    )
    .expect("write package.json");
    fs::write(
        &lockfile,
        include_str!("../../../tests/node-compat/pnpm-fixture/pnpm-lock.yaml"),
    )
    .expect("write pnpm lockfile");
    fs::write(
        &profile_report,
        r#"{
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
                    "featureFlags": ["runtime.core"]
                }
            }
        }"#,
    )
    .expect("write runtime profile report");
    fs::write(
        &module_graph,
        r#"{
            "format": "ogma.application-module-graph",
            "version": 1,
            "modules": [
                {
                    "specifier": "ogma:root",
                    "version": "1.0.0",
                    "kind": "host",
                    "dependencies": ["ogma:leaf"],
                    "exports": ["run"],
                    "required_features": ["runtime.core"],
                    "required_capabilities": [],
                    "native_requirements": []
                },
                {
                    "specifier": "ogma:leaf",
                    "version": "1.0.0",
                    "kind": "host",
                    "dependencies": [],
                    "exports": ["value"],
                    "required_features": [],
                    "required_capabilities": [],
                    "native_requirements": []
                },
                {
                    "specifier": "ogma:unused",
                    "version": "1.0.0",
                    "kind": "host",
                    "dependencies": [],
                    "exports": ["unused"],
                    "required_features": [],
                    "required_capabilities": [],
                    "native_requirements": []
                }
            ],
            "roots": ["ogma:root"],
            "runtime_imports": [
                {
                    "from": "application",
                    "specifier": "ogma:root",
                    "imported_names": ["run"]
                }
            ],
            "native_module_references": [],
            "granted_capabilities": [],
            "enabled_native_requirements": []
        }"#,
    )
    .expect("write module graph");

    let args = [
        "deps",
        "plan",
        "--package-json",
        package_json.to_str().expect("package path"),
        "--lockfile",
        lockfile.to_str().expect("lockfile path"),
        "--target",
        env!("OGMA_CLI_TARGET_TRIPLE"),
        "--module-graph",
        module_graph.to_str().expect("module graph path"),
        "--runtime-profile-report",
        profile_report.to_str().expect("profile report path"),
        "--runtime-profile",
        "portable-interpreter-release",
    ];
    let output = run_cli(&args);
    assert!(
        output.status.success(),
        "composed dependency plan failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let plan: Value = serde_json::from_slice(&output.stdout).expect("composed build plan JSON");
    assert_eq!(plan["format"], "ogma.application-build-plan");
    assert_eq!(plan["version"], 1);
    assert_eq!(plan["target_triple"], env!("OGMA_CLI_TARGET_TRIPLE"));
    assert_eq!(plan["package_graph"]["format"], "ogma.pnpm-build-plan");
    assert_eq!(
        plan["package_graph"]["packages"].as_array().map(Vec::len),
        Some(5)
    );
    assert_eq!(
        plan["runtime_component_profile"]["profile_id"],
        "portable-interpreter-release"
    );
    assert_eq!(
        plan["module_graph"]["roots"].as_array().map(Vec::len),
        Some(1)
    );
    assert_eq!(
        plan["module_graph"]["included_modules"]
            .as_array()
            .map(Vec::len),
        Some(2)
    );
    assert_eq!(
        plan["module_graph"]["stripped_modules"],
        serde_json::json!(["ogma:unused"])
    );
    assert_eq!(
        plan["module_graph"]["required_features"],
        serde_json::json!(["runtime.core"])
    );

    let repeated = run_cli(&args);
    assert!(
        repeated.status.success(),
        "repeated composed plan failed: {}",
        String::from_utf8_lossy(&repeated.stderr)
    );
    assert_eq!(
        output.stdout, repeated.stdout,
        "composed plan must be deterministic"
    );
}

#[test]
fn build_creates_a_verified_interpreter_bundle_that_runs_without_node_tooling() {
    let directory = TestDirectory::new();
    let package_json = directory.path().join("package.json");
    let lockfile = directory.path().join("pnpm-lock.yaml");
    let source = directory.path().join("main.js");
    let bundle = directory.path().join("dist");
    let assets = directory.path().join("assets");
    let runtime_profile_report = directory.path().join("runtime-profile-report.json");
    let module_graph = directory.path().join("module-graph.json");
    fs::write(
        &runtime_profile_report,
        r#"{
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
        }"#,
    )
    .expect("write validated runtime profile report");
    fs::write(
        &module_graph,
        r#"{
            "format": "ogma.application-module-graph",
            "version": 1,
            "modules": [],
            "roots": [],
            "runtime_imports": [],
            "native_module_references": [],
            "granted_capabilities": [],
            "enabled_native_requirements": []
        }"#,
    )
    .expect("write application module graph");
    fs::create_dir_all(assets.join("nested")).expect("create nested assets");
    fs::write(assets.join("logo.svg"), b"<svg/>").expect("write binary asset");
    fs::write(assets.join("nested/data.bin"), [0, 1, 2, 255]).expect("write nested asset");
    fs::write(assets.join("empty.txt"), []).expect("write empty asset");

    let package_json_contents = include_str!("../../../tests/node-compat/pnpm-fixture/package.json")
        .replace(
            "\"private\": true,",
            "\"private\": true,\n  \"scripts\": {\n    \"postinstall\": \"node -e \\\"require('fs').writeFileSync('lifecycle-was-executed.txt', 'yes')\\\"\"\n  },",
        );
    fs::write(&package_json, &package_json_contents).expect("write package.json");
    fs::write(
        &lockfile,
        include_str!("../../../tests/node-compat/pnpm-fixture/pnpm-lock.yaml"),
    )
    .expect("write pnpm lockfile");
    fs::write(
        &source,
        "function add(value) { return value + 2; }\nlet result = add(40);\n",
    )
    .expect("write JavaScript entry");

    let compiler_revision = "a".repeat(40);
    let runtime_revision = "b".repeat(40);
    let output = Command::new(env!("CARGO_BIN_EXE_ogma"))
        .args([
            "build",
            source.to_str().expect("source path"),
            "--package-json",
            package_json.to_str().expect("package path"),
            "--lockfile",
            lockfile.to_str().expect("lockfile path"),
            "--target",
            env!("OGMA_CLI_TARGET_TRIPLE"),
            "--compiler-revision",
            &compiler_revision,
            "--runtime-revision",
            &runtime_revision,
            "--assets",
            assets.to_str().expect("assets path"),
            "--runtime-profile-report",
            runtime_profile_report
                .to_str()
                .expect("runtime profile report path"),
            "--runtime-profile",
            "portable-interpreter-release",
            "--module-graph",
            module_graph.to_str().expect("module graph path"),
            "-o",
            bundle.to_str().expect("bundle path"),
        ])
        .output()
        .expect("run ogma build");
    assert!(
        output.status.success(),
        "build failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let summary: Value = serde_json::from_slice(&output.stdout).expect("build summary JSON");
    assert_eq!(summary["command"], "build");
    assert_eq!(summary["profile"], "interpreter-only");
    assert_eq!(summary["target"], env!("OGMA_CLI_TARGET_TRIPLE"));
    assert_eq!(summary["portable_artifacts"], 2);
    assert_eq!(summary["packages"], 5);
    assert_eq!(summary["dependencies"], 5);

    let manifest_path = bundle.join("manifest.ogma.json");
    let manifest: Value = serde_json::from_slice(&fs::read(&manifest_path).expect("read manifest"))
        .expect("hybrid manifest JSON");
    assert_eq!(manifest["profile_mode"], "interpreter_only");
    assert_eq!(manifest["build"]["compiler_revision"], compiler_revision);
    assert_eq!(
        manifest["build"]["required_runtime_revision"],
        runtime_revision
    );
    assert_eq!(manifest["build"]["production_backend_selected"], false);
    assert_eq!(manifest["target"]["support_status"], "portable");
    assert_eq!(manifest["native_objects"].as_array().map(Vec::len), Some(0));
    assert_eq!(
        manifest["runtime_component_profile"]["profile_id"],
        "portable-interpreter-release"
    );
    assert_eq!(
        manifest["runtime_component_profile"]["execution_backend"],
        "portable-interpreter"
    );
    assert_eq!(manifest["feature_flags"].as_array().map(Vec::len), Some(3));
    assert_eq!(
        manifest["module_graph"]["required_features"]
            .as_array()
            .map(Vec::len),
        Some(0)
    );
    assert_eq!(
        manifest["module_graph"]["native_provider_plan"],
        Value::Null
    );
    assert_eq!(
        manifest["portable_artifacts"].as_array().map(Vec::len),
        Some(2)
    );
    assert_eq!(manifest["functions"].as_array().map(Vec::len), Some(2));

    let build_plan: Value = serde_json::from_slice(
        &fs::read(bundle.join("pnpm-build-plan.json")).expect("read pnpm plan"),
    )
    .expect("pnpm plan JSON");
    assert_eq!(build_plan["format"], "ogma.pnpm-build-plan");
    assert_eq!(build_plan["pnpm_version"], "12.18.0");

    let application_manifest_bytes =
        fs::read(bundle.join("application.ogma.json")).expect("read application manifest");
    let application_manifest: ApplicationManifest =
        serde_json::from_slice(&application_manifest_bytes).expect("application manifest JSON");
    application_manifest
        .validate_bundle(&bundle)
        .expect("verify top-level application bundle manifest");
    assert_eq!(application_manifest.format, "ogma.application-bundle");
    assert_eq!(
        application_manifest.target_triple,
        env!("OGMA_CLI_TARGET_TRIPLE")
    );
    assert_eq!(application_manifest.execution_profile, "interpreter_only");
    assert_eq!(
        application_manifest.package_graph.lockfile_sha256,
        build_plan["lockfile_sha256"]
    );
    assert_eq!(application_manifest.package_graph.package_count, 5);
    assert_eq!(application_manifest.lifecycle.execution, "never");
    assert!(application_manifest.runtime_sidecars.len() >= 2);
    assert_eq!(
        application_manifest.runtime_host.path,
        if env!("OGMA_CLI_TARGET_TRIPLE").contains("windows") {
            "ogma-host.exe"
        } else {
            "ogma-host"
        }
    );
    assert_eq!(application_manifest.assets.len(), 3);
    assert!(
        application_manifest
            .assets
            .iter()
            .any(|item| item.path == "assets/logo.svg")
    );
    assert!(
        application_manifest
            .assets
            .iter()
            .any(|item| item.path == "assets/nested/data.bin")
    );
    assert!(
        application_manifest
            .assets
            .iter()
            .any(|item| item.path == "assets/empty.txt" && item.size_bytes == 0)
    );
    assert_eq!(
        fs::read(bundle.join("assets/nested/data.bin")).expect("bundled asset"),
        [0, 1, 2, 255]
    );
    let bundled_host = bundle.join(&application_manifest.runtime_host.path);
    assert!(
        bundled_host.is_file(),
        "bundled Runtime host must be present: {}",
        bundled_host.display()
    );
    let host_abi_output = Command::new(&bundled_host)
        .arg("--runtime-abi-json")
        .output()
        .expect("query bundled host Runtime ABI");
    assert!(
        host_abi_output.status.success(),
        "bundled host ABI query failed: {}",
        String::from_utf8_lossy(&host_abi_output.stderr)
    );
    let host_abi: Value =
        serde_json::from_slice(&host_abi_output.stdout).expect("bundled host Runtime ABI JSON");
    assert_eq!(host_abi, application_manifest.runtime_abi);
    assert!(
        application_manifest
            .runtime_sidecars
            .iter()
            .any(|item| item.path == "app.ogmb.d/unit.json")
    );
    assert!(
        application_manifest
            .runtime_sidecars
            .iter()
            .any(|item| item.path.ends_with(".ogmb"))
    );
    assert_eq!(
        application_manifest
            .lifecycle
            .declared_scripts
            .get("postinstall")
            .map(String::as_str),
        Some("node -e \"require('fs').writeFileSync('lifecycle-was-executed.txt', 'yes')\"")
    );
    assert!(!bundle.join("lifecycle-was-executed.txt").exists());
    assert_eq!(
        Path::new(summary["manifest"].as_str().expect("manifest path"))
            .file_name()
            .and_then(|name| name.to_str()),
        Some("application.ogma.json")
    );

    let package_json_bytes = fs::read(bundle.join("package.json")).expect("original package.json");
    fs::write(bundle.join("package.json"), br#"{"name":"tampered"}"#)
        .expect("tamper with package.json");
    assert!(
        application_manifest.validate_bundle(&bundle).is_err(),
        "bundle validator must detect a modified package manifest",
    );
    fs::write(bundle.join("package.json"), package_json_bytes).expect("restore package.json");
    application_manifest
        .validate_bundle(&bundle)
        .expect("restored package.json integrity");

    let sidecar = application_manifest
        .runtime_sidecars
        .iter()
        .find(|item| item.path.ends_with(".ogmb"))
        .expect("runtime sidecar helper artifact");
    let sidecar_path = bundle.join(&sidecar.path);
    let sidecar_bytes = fs::read(&sidecar_path).expect("read runtime sidecar helper");
    fs::write(&sidecar_path, b"tampered sidecar").expect("tamper runtime sidecar helper");
    assert!(
        application_manifest.validate_bundle(&bundle).is_err(),
        "bundle validator must detect a modified runtime-loaded sidecar",
    );
    fs::write(&sidecar_path, sidecar_bytes).expect("restore runtime sidecar helper");
    application_manifest
        .validate_bundle(&bundle)
        .expect("restored runtime sidecar integrity");

    let mut mismatched_boot_provenance = application_manifest.clone();
    mismatched_boot_provenance
        .package_graph
        .pnpm_boot_document_sha256 = Some("f".repeat(64));
    assert!(
        mismatched_boot_provenance.validate_bundle(&bundle).is_err(),
        "bundle validator must bind optional pnpm boot-document provenance to the build plan",
    );

    let mut mismatched_portable_inventory = application_manifest.clone();
    mismatched_portable_inventory.portable_artifacts.reverse();
    assert!(
        mismatched_portable_inventory
            .validate_bundle(&bundle)
            .is_err(),
        "bundle validator must bind portable artifacts to the canonical OGM-68 inventory",
    );

    let mut mismatched_lifecycle_scripts = application_manifest.clone();
    mismatched_lifecycle_scripts
        .lifecycle
        .declared_scripts
        .clear();
    assert!(
        mismatched_lifecycle_scripts.validate_contract().is_err(),
        "bundle manifest must preserve exactly the lifecycle scripts from package.json",
    );

    let asset_path = bundle.join("assets/nested/data.bin");
    let asset_bytes = fs::read(&asset_path).expect("read copied asset");
    fs::write(&asset_path, b"tampered asset").expect("tamper copied asset");
    assert!(
        application_manifest.validate_bundle(&bundle).is_err(),
        "application manifest must detect modified assets",
    );
    fs::write(&asset_path, asset_bytes).expect("restore copied asset");
    application_manifest
        .validate_bundle(&bundle)
        .expect("restored asset integrity");

    assert!(bundle.join("package.json").is_file());
    assert!(!bundle.join("node_modules").exists());
    let windows_target = env!("OGMA_CLI_TARGET_TRIPLE").contains("windows");
    let launcher_path = bundle.join(if windows_target { "run.cmd" } else { "run.sh" });
    assert!(
        launcher_path.is_file(),
        "launcher for target must be present"
    );
    assert!(
        !bundle
            .join(if windows_target { "run.sh" } else { "run.cmd" })
            .exists()
    );
    let launcher = fs::read_to_string(&launcher_path).expect("read target launcher");
    assert!(launcher.contains("ogma-host"));
    assert!(launcher.contains(" run "));
    assert!(launcher.contains("application.ogma.json"));
    assert!(!launcher.contains("app.ogmb"));
    assert!(!launcher.contains("ogma run"));
    assert!(!launcher.contains("node "));
    assert!(!launcher.contains("npm "));
    assert!(!launcher.contains("pnpm "));
    let portable = manifest["portable_artifacts"]
        .as_array()
        .expect("portable artifact list");
    for artifact in portable {
        let relative = artifact["relative_path"]
            .as_str()
            .expect("artifact relative path");
        assert!(
            bundle.join(relative).is_file(),
            "missing portable artifact {relative}"
        );
    }

    // Execute the exact host copied into the package. This proves the launcher
    // no longer depends on PATH, another Ogma CLI install or Node/pnpm tooling.
    let bundled_host = bundle.join(&application_manifest.runtime_host.path);
    let direct_host_run = Command::new(&bundled_host)
        .args([
            "run",
            bundle
                .join("application.ogma.json")
                .to_str()
                .expect("application manifest path"),
        ])
        .env("PATH", "")
        .output()
        .expect("execute bundled Rust host without PATH");
    assert!(
        direct_host_run.status.success(),
        "bundled Rust host failed: {}",
        String::from_utf8_lossy(&direct_host_run.stderr)
    );

    #[cfg(windows)]
    let launcher_run = Command::new(
        PathBuf::from(std::env::var_os("SystemRoot").expect("SystemRoot"))
            .join("System32")
            .join("cmd.exe"),
    )
    .args(["/C", launcher_path.to_str().expect("launcher path")])
    .current_dir(&bundle)
    .env("PATH", "")
    .output()
    .expect("execute bundled Windows launcher");
    #[cfg(not(windows))]
    let launcher_run = Command::new(&launcher_path)
        .current_dir(&bundle)
        .env("PATH", "")
        .output()
        .expect("execute bundled Unix launcher");
    assert!(
        launcher_run.status.success(),
        "bundled launcher failed without PATH: {}",
        String::from_utf8_lossy(&launcher_run.stderr)
    );

    let repeated_bundle = directory.path().join("dist-repeat");
    let repeated = Command::new(env!("CARGO_BIN_EXE_ogma"))
        .args([
            "build",
            source.to_str().expect("source path"),
            "--package-json",
            package_json.to_str().expect("package path"),
            "--lockfile",
            lockfile.to_str().expect("lockfile path"),
            "--target",
            env!("OGMA_CLI_TARGET_TRIPLE"),
            "--compiler-revision",
            &compiler_revision,
            "--runtime-revision",
            &runtime_revision,
            "--assets",
            assets.to_str().expect("assets path"),
            "--runtime-profile-report",
            runtime_profile_report
                .to_str()
                .expect("runtime profile report path"),
            "--runtime-profile",
            "portable-interpreter-release",
            "--module-graph",
            module_graph.to_str().expect("module graph path"),
            "-o",
            repeated_bundle.to_str().expect("repeat bundle path"),
        ])
        .output()
        .expect("repeat identical build");
    assert!(
        repeated.status.success(),
        "repeat build failed: {}",
        String::from_utf8_lossy(&repeated.stderr)
    );
    assert_eq!(
        collect_bundle_files(&bundle),
        collect_bundle_files(&repeated_bundle),
        "identical pinned build inputs must produce a byte-identical bundle",
    );

    let overwritten = Command::new(env!("CARGO_BIN_EXE_ogma"))
        .args([
            "build",
            source.to_str().expect("source path"),
            "--package-json",
            package_json.to_str().expect("package path"),
            "--lockfile",
            lockfile.to_str().expect("lockfile path"),
            "--target",
            env!("OGMA_CLI_TARGET_TRIPLE"),
            "--compiler-revision",
            &compiler_revision,
            "--runtime-revision",
            &runtime_revision,
            "-o",
            bundle.to_str().expect("bundle path"),
        ])
        .output()
        .expect("attempt overwrite");
    assert!(!overwritten.status.success());
    assert!(String::from_utf8_lossy(&overwritten.stderr).contains("refusing to overwrite"));
}

#[test]
fn build_rejects_aot_profiles_and_requires_pinned_revisions() {
    let directory = TestDirectory::new();
    let package_json = directory.path().join("package.json");
    let lockfile = directory.path().join("pnpm-lock.yaml");
    let source = directory.path().join("main.js");
    fs::write(
        &package_json,
        include_str!("../../../tests/node-compat/pnpm-fixture/package.json"),
    )
    .expect("write package.json");
    fs::write(
        &lockfile,
        include_str!("../../../tests/node-compat/pnpm-fixture/pnpm-lock.yaml"),
    )
    .expect("write pnpm lockfile");
    fs::write(&source, "let value = 42;\n").expect("write source");

    let unsupported = run_cli(&[
        "build",
        source.to_str().expect("source path"),
        "-o",
        directory
            .path()
            .join("native")
            .to_str()
            .expect("output path"),
        "--target",
        env!("OGMA_CLI_TARGET_TRIPLE"),
        "--compiler-revision",
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "--runtime-revision",
        "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        "--profile",
        "native-aot",
    ]);
    assert_eq!(unsupported.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&unsupported.stderr)
            .contains("expected interpreter-only or hybrid-candidate")
    );

    let missing_revision = run_cli(&[
        "build",
        source.to_str().expect("source path"),
        "-o",
        directory
            .path()
            .join("portable")
            .to_str()
            .expect("output path"),
        "--target",
        env!("OGMA_CLI_TARGET_TRIPLE"),
    ]);
    assert_eq!(missing_revision.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&missing_revision.stderr).contains("--compiler-revision"));
}

#[test]
fn build_treats_js_entry_as_esm_when_package_type_is_module_and_bundles_dependencies() {
    let directory = TestDirectory::new();
    let package_json = directory.path().join("package.json");
    let lockfile = directory.path().join("pnpm-lock.yaml");
    let source = directory.path().join("main.js");
    let dependency = directory.path().join("math.js");
    let bundle = directory.path().join("esm-dist");

    let package_manifest = include_str!("../../../tests/node-compat/pnpm-fixture/package.json")
        .replace(
            "\"private\": true,",
            "\"private\": true,\n  \"type\": \"module\",",
        );
    fs::write(&package_json, package_manifest).expect("write package.json");
    fs::write(
        &lockfile,
        include_str!("../../../tests/node-compat/pnpm-fixture/pnpm-lock.yaml"),
    )
    .expect("write pnpm lockfile");
    fs::write(
        &source,
        "import { double } from \"./math.js\";\nexport const result = double(21);\n",
    )
    .expect("write ESM entry");
    fs::write(
        &dependency,
        "export function double(value) { return value * 2; }\n",
    )
    .expect("write ESM dependency");

    let compiler_revision = "c".repeat(40);
    let runtime_revision = "d".repeat(40);
    let output = Command::new(env!("CARGO_BIN_EXE_ogma"))
        .args([
            "build",
            source.to_str().expect("source path"),
            "--package-json",
            package_json.to_str().expect("package path"),
            "--lockfile",
            lockfile.to_str().expect("lockfile path"),
            "--target",
            env!("OGMA_CLI_TARGET_TRIPLE"),
            "--compiler-revision",
            &compiler_revision,
            "--runtime-revision",
            &runtime_revision,
            "-o",
            bundle.to_str().expect("bundle path"),
        ])
        .output()
        .expect("build ESM application");
    assert!(
        output.status.success(),
        "ESM build failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let summary: Value = serde_json::from_slice(&output.stdout).expect("ESM build summary");
    let entry = summary["entry_artifact"].as_str().expect("entry artifact");
    let executed = run_cli(&["run", entry]);
    assert!(
        executed.status.success(),
        "ESM application failed: {}",
        String::from_utf8_lossy(&executed.stderr)
    );
    let result: Value = serde_json::from_slice(&executed.stdout).expect("ESM runtime report");
    assert_eq!(result["completion"], "evaluated");
    assert_eq!(result["exports"]["result"].as_f64(), Some(42.0));
    assert_eq!(result["modules"].as_array().map(Vec::len), Some(2));

    let manifest: ApplicationManifest = serde_json::from_slice(
        &fs::read(bundle.join("application.ogma.json")).expect("application manifest"),
    )
    .expect("application manifest JSON");
    manifest
        .validate_bundle(&bundle)
        .expect("validate ESM bundle");
}

#[test]
fn build_fails_closed_for_native_profiles_missing_modules_and_target_mismatch() {
    let directory = TestDirectory::new();
    let package_json = directory.path().join("package.json");
    let lockfile = directory.path().join("pnpm-lock.yaml");
    let source = directory.path().join("main.js");
    let report = directory.path().join("runtime-profile-report.json");
    let missing_graph = directory.path().join("missing-module-graph.json");

    fs::write(
        &package_json,
        include_str!("../../../tests/node-compat/pnpm-fixture/package.json"),
    )
    .expect("write package.json");
    fs::write(
        &lockfile,
        include_str!("../../../tests/node-compat/pnpm-fixture/pnpm-lock.yaml"),
    )
    .expect("write pnpm lockfile");
    fs::write(&source, "let answer = 42;\n").expect("write source");

    fs::write(
        &report,
        r#"{
            "contractVersion": 1,
            "result": "PASS",
            "profilePlans": {
                "hybrid-native-release": {
                    "buildMode": "release",
                    "executionBackend": "hybrid-native",
                    "hostCompatibility": "none",
                    "includedComponents": ["host-abi", "host-module-registry", "native-aot-execution"],
                    "strippedComponents": [],
                    "featureFlags": ["runtime.host-abi", "runtime.host-modules", "execution.native-aot"]
                }
            }
        }"#,
    )
    .expect("write hybrid profile report");
    fs::write(
        &missing_graph,
        r#"{
            "format": "ogma.application-module-graph",
            "version": 1,
            "modules": [],
            "roots": ["ogma:missing"],
            "runtime_imports": [],
            "native_module_references": [],
            "granted_capabilities": [],
            "enabled_native_requirements": []
        }"#,
    )
    .expect("write graph with a missing required module");

    let compiler_revision = "a".repeat(40);
    let runtime_revision = "b".repeat(40);
    let build_args = |output: &Path| {
        vec![
            "build".to_owned(),
            source.to_string_lossy().into_owned(),
            "--package-json".to_owned(),
            package_json.to_string_lossy().into_owned(),
            "--lockfile".to_owned(),
            lockfile.to_string_lossy().into_owned(),
            "--target".to_owned(),
            env!("OGMA_CLI_TARGET_TRIPLE").to_owned(),
            "--compiler-revision".to_owned(),
            compiler_revision.clone(),
            "--runtime-revision".to_owned(),
            runtime_revision.clone(),
            "-o".to_owned(),
            output.to_string_lossy().into_owned(),
        ]
    };

    let mut native_profile_args = build_args(&directory.path().join("native-profile"));
    native_profile_args.extend([
        "--runtime-profile-report".to_owned(),
        report.to_string_lossy().into_owned(),
        "--runtime-profile".to_owned(),
        "hybrid-native-release".to_owned(),
    ]);
    let native_profile = Command::new(env!("CARGO_BIN_EXE_ogma"))
        .args(&native_profile_args)
        .output()
        .expect("run build with hybrid-native profile");
    assert_eq!(native_profile.status.code(), Some(5));
    assert!(
        String::from_utf8_lossy(&native_profile.stderr)
            .contains("requires execution backend \"portable-interpreter\""),
        "unexpected runtime-profile diagnostic: {}",
        String::from_utf8_lossy(&native_profile.stderr)
    );

    let mut missing_module_args = build_args(&directory.path().join("missing-module"));
    missing_module_args.extend([
        "--module-graph".to_owned(),
        missing_graph.to_string_lossy().into_owned(),
    ]);
    let missing_module = Command::new(env!("CARGO_BIN_EXE_ogma"))
        .args(&missing_module_args)
        .output()
        .expect("run build with unresolved module graph");
    assert_eq!(missing_module.status.code(), Some(5));
    assert!(
        String::from_utf8_lossy(&missing_module.stderr)
            .contains("requires application_host with a statically linked Cargo bin target"),
        "unexpected unresolved-module diagnostic: {}",
        String::from_utf8_lossy(&missing_module.stderr)
    );

    let mut mismatched_target_args = build_args(&directory.path().join("wrong-target"));
    let target_position = mismatched_target_args
        .iter()
        .position(|value| value == "--target")
        .expect("target option");
    mismatched_target_args[target_position + 1] = "aarch64-unknown-linux-gnu".to_owned();
    let mismatched_target = Command::new(env!("CARGO_BIN_EXE_ogma"))
        .args(&mismatched_target_args)
        .output()
        .expect("run build with a different host target");
    assert_eq!(mismatched_target.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&mismatched_target.stderr)
            .contains("differs from this ogma-host build target"),
        "unexpected target diagnostic: {}",
        String::from_utf8_lossy(&mismatched_target.stderr)
    );
}

#[test]
fn bundled_host_rejects_application_target_mismatch() {
    let current = ogma_host::current_target_triple();
    assert!(ogma_host::validate_application_target(current, current).is_ok());
    assert!(
        ogma_host::validate_application_target("aarch64-unknown-linux-gnu", current)
            .unwrap_err()
            .contains("application requires target")
    );
}

#[test]
fn bundled_host_library_rejects_runtime_abi_incompatibility() {
    let current = ogma_embedding::OgmaAbiVersion::current();
    let supported = serde_json::json!({
        "major": current.major,
        "minimum_minor": current.minor.saturating_sub(1),
        "patch": 0,
        "feature_bits": current.features & 0b111
    });
    assert!(
        ogma_host::validate_runtime_abi(&supported, current).is_ok(),
        "compatible ABI subset must be accepted"
    );

    let wrong_major = serde_json::json!({
        "major": current.major.saturating_add(1),
        "minimum_minor": 0,
        "patch": 0,
        "feature_bits": 0
    });
    assert!(
        ogma_host::validate_runtime_abi(&wrong_major, current)
            .unwrap_err()
            .contains("ABI major")
    );

    let newer_minor = serde_json::json!({
        "major": current.major,
        "minimum_minor": current.minor.saturating_add(1),
        "patch": 0,
        "feature_bits": 0
    });
    assert!(
        ogma_host::validate_runtime_abi(&newer_minor, current)
            .unwrap_err()
            .contains("ABI minor")
    );

    let unknown_features = serde_json::json!({
        "major": current.major,
        "minimum_minor": current.minor,
        "patch": 0,
        "feature_bits": 1_u64 << 63
    });
    assert!(
        ogma_host::validate_runtime_abi(&unknown_features, current)
            .unwrap_err()
            .contains("feature bits")
    );
}

#[cfg(feature = "cranelift-candidate")]
#[test]
fn pinned_cge_brick_breaker_game_parses_and_compiles_with_the_production_frontend() {
    let allocator = Allocator::default();
    let source_text = include_str!(
        "../../../benchmarks/backend-codegen/sources/cge-experiments-brick-breaker-game.ts"
    );
    let source = SourceFile::new(
        "ogm100-pinned-brick-breaker",
        "memory:///ogm100-pinned-brick-breaker.ts",
        None,
        source_text,
    )
    .expect("pinned Brick Breaker source file");
    let parsed = parse_typescript(
        &allocator,
        &source,
        ParseRequestOptions {
            goal: ParseGoal::Module,
            mode: ParseMode::Sloppy,
        },
        false,
    )
    .expect("pinned Brick Breaker must parse without changing the baseline source");
    let module =
        compile(&parsed).expect("pinned Brick Breaker must produce verified canonical Core IR");
    assert_eq!(
        module.functions.len(),
        16,
        "the pinned game must preserve its complete verified function inventory"
    );
    let update_paddle = module
        .functions
        .iter()
        .find(|document| {
            let mut first_line = u32::MAX;
            let mut last_line = 0_u32;
            for instruction in document
                .function
                .blocks
                .iter()
                .flat_map(|block| block.instructions.iter())
            {
                if let Source::User { start, end, .. } = &instruction.source {
                    first_line = first_line.min(start.line);
                    last_line = last_line.max(end.line);
                }
            }
            first_line == 279 && last_line == 294
        })
        .expect("source provenance must identify the real updatePaddle method at lines 279-294");
    let update_paddle_decision =
        assess_function(update_paddle).expect("classify the real pinned updatePaddle method");
    let update_paddle_fallback = match update_paddle_decision {
        NativeFunctionEligibility::Native { .. } => Vec::new(),
        NativeFunctionEligibility::PortableFallback { reasons } => reasons,
    };
    assert!(
        !update_paddle_fallback.is_empty(),
        "EngineApi calls and mutable class state must remain portable in this bounded native subset"
    );

    let velocity_expression = "let velocity = direction * 8.0;";
    assert_eq!(
        source_text.matches(velocity_expression).count(),
        1,
        "pinned method arithmetic transform must be unambiguous"
    );
    let mut transformed_source =
        String::from("import { setLinearVelocity } from \"ogma:brick-breaker-engine\";\n");
    transformed_source.push_str(&source_text.replacen(
        velocity_expression,
        "let velocity = brickBreakerPaddleRawVelocity(direction);",
        1,
    ));
    transformed_source.push('\n');
    transformed_source.push_str(include_str!(
        "../../../benchmarks/backend-codegen/sources/ogm62-brick-breaker-paddle-raw-velocity.ts"
    ));
    transformed_source.push('\n');
    transformed_source.push_str(include_str!(
        "../../../benchmarks/backend-codegen/sources/ogm100-brick-breaker-game-lifecycle-host.js"
    ));
    let transformed = SourceFile::new(
        "ogm100-pinned-brick-breaker-native-leaf",
        "memory:///ogm100-pinned-brick-breaker-native-leaf.ts",
        None,
        transformed_source.as_str(),
    )
    .expect("valid deterministic Brick Breaker native-leaf source");
    let transformed_parsed = parse_typescript(
        &allocator,
        &transformed,
        ParseRequestOptions {
            goal: ParseGoal::Module,
            mode: ParseMode::Sloppy,
        },
        false,
    )
    .expect("derived whole-game source parses");
    let transformed_module = compile(&transformed_parsed)
        .expect("derived whole game compiles through the production Core IR compiler");
    let native_leaf = transformed_module
        .functions
        .iter()
        .find(|document| document.function.name == "brickBreakerPaddleRawVelocity")
        .expect("extracted numeric leaf must be present in the derived whole-game Core IR");
    let native_leaf_decision =
        assess_function(native_leaf).expect("classify the original game-derived native leaf");
    assert!(
        matches!(
            native_leaf_decision,
            NativeFunctionEligibility::Native { .. }
        ),
        "the exact arithmetic leaf extracted from pinned updatePaddle must be admitted to native AOT: {native_leaf_decision:?}"
    );
    println!(
        "OGM62_PINNED_BRICK_BREAKER_LIFECYCLE_COMPILED source_revision=404916d5416077528920d9dbbf5a4769f5c8a502 functions={} update_paddle={} update_paddle_fallback_reasons={} extracted_leaf={} extracted_leaf_native=true",
        module.functions.len(),
        update_paddle.function.id,
        update_paddle_fallback.len(),
        native_leaf.function.id
    );
    println!(
        "OGM62_PINNED_BRICK_BREAKER_COMPILED functions={}",
        module.functions.len()
    );
}
#[cfg(feature = "cranelift-candidate")]
#[test]
fn ogm66_global_reentry_leaf_and_factory_have_no_lexical_captures() {
    let allocator = Allocator::default();
    let source_text = "function runOgm66FuelBridge(bridge, iterations) { const receiver = { base: 0 }; receiver.bridge = bridge; const target = function(limit, unused) { const reentry = globalThis.rustReentryLeaf; let current = 0; while (current < limit) { current = current + reentry(0); } return current; }; return receiver.bridge(target, receiver, iterations, 0); } function rustReentryFactory() { globalThis.rustReentryLeaf = function(value) { return value + 2; }; globalThis.rustReentryWrapper = function(value) { const reentry = globalThis.rustReentryLeaf; return reentry(value); }; return globalThis.rustReentryWrapper; }";
    let source = SourceFile::new(
        "ogm66-global-reentry",
        "memory:///ogm66-global-reentry.js",
        None,
        source_text,
    )
    .expect("valid OGM-66 re-entry source");
    let parsed = parse_typescript(
        &allocator,
        &source,
        ParseRequestOptions {
            goal: ParseGoal::Module,
            mode: ParseMode::Sloppy,
        },
        false,
    )
    .expect("OGM-66 global re-entry source parses");
    let module = compile(&parsed).expect("OGM-66 global re-entry source compiles to Core IR");
    let leaf_offset = source_text
        .find("function(value) { return value + 2; }")
        .expect("anonymous re-entry function source offset");
    let leaf_name = format!("<function@{leaf_offset}>");
    let leaf = module
        .functions
        .iter()
        .find(|document| document.function.name == leaf_name)
        .unwrap_or_else(|| panic!("missing OGM-66 anonymous re-entry function {leaf_name}"));
    let fuel_bridge = module
        .functions
        .iter()
        .find(|document| document.function.name == "runOgm66FuelBridge")
        .expect("missing OGM-66 fuel bridge function");
    let wrapper_offset = source_text
        .find("function(value) { const reentry = globalThis.rustReentryLeaf; return reentry(value); }")
        .expect("anonymous re-entry wrapper source offset");
    let wrapper_name = format!("<function@{wrapper_offset}>");
    let wrapper = module
        .functions
        .iter()
        .find(|document| document.function.name == wrapper_name)
        .unwrap_or_else(|| panic!("missing OGM-66 anonymous re-entry wrapper {wrapper_name}"));
    let factory = module
        .functions
        .iter()
        .find(|document| document.function.name == "rustReentryFactory")
        .expect("missing OGM-66 re-entry factory");
    assert!(source_text.contains("const reentry = globalThis.rustReentryLeaf;"));
    assert!(source_text.contains("current = current + reentry(0)"));
    assert!(source_text.contains("return reentry(value)"));
    assert!(source_text.contains("return globalThis.rustReentryWrapper"));
    for function in [leaf, wrapper, factory, fuel_bridge] {
        assert!(
            function.function.captures.is_empty(),
            "OGM-66 entry function {} must not require lexical captures: {:?}",
            function.function.name,
            function.function.captures
        );
    }
}
#[cfg(feature = "cranelift-candidate")]
#[test]
fn brick_breaker_paddle_raw_velocity_leaf_is_admitted_by_the_application_candidate() {
    let allocator = Allocator::default();
    let source_text = include_str!(
        "../../../benchmarks/backend-codegen/sources/ogm62-brick-breaker-paddle-raw-velocity.ts"
    );
    let source = SourceFile::new(
        "ogm62-brick-breaker-paddle-raw-velocity",
        "memory:///ogm62-brick-breaker-paddle-raw-velocity.ts",
        None,
        source_text,
    )
    .expect("valid extracted consumer source");
    let parsed = parse_typescript(&allocator, &source, ParseRequestOptions::default(), false)
        .expect("extracted Brick Breaker function parses");
    let module = compile(&parsed).expect("production frontend emits canonical Core IR");
    let function = module
        .functions
        .iter()
        .find(|document| document.function.name == "brickBreakerPaddleRawVelocity")
        .expect("pinned consumer leaf is present in Core IR");
    let eligibility = assess_function(function).expect("application candidate admission");
    assert!(
        matches!(eligibility, NativeFunctionEligibility::Native { .. }),
        "extracted Brick Breaker raw-velocity leaf must have a concrete native candidate: {eligibility:?}"
    );
}

#[cfg(feature = "cranelift-candidate")]
#[test]
fn hybrid_candidate_source_fixture_compiles_with_the_production_frontend() {
    let source_text = format!(
        "{}\n{}\n{}\nlet result = ogm63_native_dispatch(ogm63_source_branch);\nif (result !== 11.0) throw 'hybrid execution mismatch';\n",
        include_str!(
            "../../../benchmarks/backend-codegen/sources/ogm62-brick-breaker-paddle-host-slice.ts"
        ),
        include_str!(
            "../../../benchmarks/backend-codegen/sources/ogm62-brick-breaker-paddle-raw-velocity.ts"
        ),
        include_str!("../../../benchmarks/backend-codegen/sources/ogm63-source-branch.js")
    );
    let allocator = Allocator::default();
    let source = SourceFile::new(
        "ogm94-hybrid-candidate",
        "memory:///ogm94-hybrid-candidate.js",
        None,
        source_text.as_str(),
    )
    .expect("valid hybrid candidate source");
    let parsed = parse_typescript(
        &allocator,
        &source,
        ParseRequestOptions {
            goal: ParseGoal::Module,
            mode: ParseMode::Sloppy,
        },
        false,
    )
    .expect("hybrid TypeScript/ESM candidate source parses");
    let compiled =
        compile_to_bytecode(&parsed).expect("hybrid candidate source compiles to verified OGMB");
    assert!(
        compiled
            .functions
            .iter()
            .any(|function| !function.artifact.bytes.is_empty()),
        "hybrid source must produce verified portable fallback artifacts"
    );
}

#[cfg(all(
    feature = "cranelift-candidate",
    target_os = "linux",
    target_arch = "x86_64"
))]
#[test]
fn hybrid_candidate_bundle_runs_native_f64_and_portable_ogmb_in_one_runtime() {
    let directory = TestDirectory::new();
    let package_json = directory.path().join("package.json");
    let lockfile = directory.path().join("pnpm-lock.yaml");
    let source = directory.path().join("main.ts");
    let runtime_profile_report = directory.path().join("runtime-profile-report.json");
    let module_graph = directory.path().join("module-graph.json");
    let bundle = directory.path().join("hybrid-dist");

    fs::write(
        &package_json,
        include_str!("../../../tests/node-compat/pnpm-fixture/package.json"),
    )
    .expect("write package.json");
    fs::write(
        &lockfile,
        include_str!("../../../tests/node-compat/pnpm-fixture/pnpm-lock.yaml"),
    )
    .expect("write pnpm lockfile");
    let host_manifest = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/application-host/Cargo.toml")
        .canonicalize()
        .expect("resolve Brick Breaker test application host Cargo.toml");
    let pinned_game_source = include_str!(
        "../../../benchmarks/backend-codegen/sources/cge-experiments-brick-breaker-game.ts"
    );
    let velocity_expression = "let velocity = direction * 8.0;";
    assert_eq!(
        pinned_game_source.matches(velocity_expression).count(),
        1,
        "the pinned updatePaddle transform must have one exact source anchor"
    );
    let native_candidate_game_source = pinned_game_source.replacen(
        velocity_expression,
        "let velocity = brickBreakerPaddleRawVelocity(direction);",
        1,
    );
    let mut source_text = format!(
        "{}\n{}\n{}\n{}\n\
         let result = ogm63_native_dispatch(ogm63_source_branch);\n\
         if (result !== 11.0) throw 'hybrid execution mismatch';\n\
         if (brickBreakerUpdatePaddle(42, -1, 0) !== -8.0) throw 'left paddle velocity mismatch';\n\
         if (brickBreakerUpdatePaddle(42, -0.5, 0) !== -4.0) throw 'fractional paddle velocity mismatch';\n\
         if (brickBreakerUpdatePaddle(42, 0, 0) !== 0.0) throw 'stationary paddle velocity mismatch';\n\
         if (brickBreakerUpdatePaddle(42, 0.5, 0) !== 4.0) throw 'positive paddle velocity mismatch';\n\
         if (brickBreakerUpdatePaddle(42, 1, 0) !== 8.0) throw 'maximum paddle velocity mismatch';\n\
         if (brickBreakerUpdatePaddle(42, 2, 0) !== 8.0) throw 'input clamp mismatch';\n\
         if (brickBreakerUpdatePaddle(42, -1, -3.95) !== 0.0) throw 'left wall boundary mismatch';\n\
         if (brickBreakerUpdatePaddle(42, 1, 3.95) !== 0.0) throw 'right wall boundary mismatch';\n\
         if (brickBreakerUpdatePaddle(42, -1, -3.94) !== -8.0) throw 'left wall interior mismatch';\n",
        include_str!(
            "../../../benchmarks/backend-codegen/sources/ogm62-brick-breaker-paddle-host-slice.ts"
        ),
        include_str!(
            "../../../benchmarks/backend-codegen/sources/ogm62-brick-breaker-paddle-raw-velocity.ts"
        ),
        include_str!("../../../benchmarks/backend-codegen/sources/ogm63-source-branch.js"),
        native_candidate_game_source,
    );
    source_text.push_str(include_str!(
        "../../../benchmarks/backend-codegen/sources/ogm100-brick-breaker-game-lifecycle-host.js"
    ));
    fs::write(&source, source_text).expect("write hybrid entry source");
    fs::write(
        &runtime_profile_report,
        r#"{
            "contractVersion": 1,
            "result": "PASS",
            "repositoryRevision": "cccccccccccccccccccccccccccccccccccccccc",
            "profilePlans": {
                "hybrid-native-release": {
                    "buildMode": "release",
                    "executionBackend": "hybrid-native",
                    "hostCompatibility": "none",
                    "includedComponents": ["host-abi", "host-module-registry", "native-aot-execution", "runtime-core"],
                    "strippedComponents": [],
                    "featureFlags": ["runtime.host-abi", "runtime.host-modules", "execution.native-aot", "runtime.core"]
                }
            }
        }"#,
    )
    .expect("write experimental hybrid runtime profile");
    let module_graph_contents = serde_json::json!({
        "format": "ogma.application-module-graph",
        "version": 1,
        "modules": [{
            "specifier": "ogma:brick-breaker-engine",
            "version": "1.0.0",
            "kind": "host",
            "dependencies": [],
            "exports": ["setLinearVelocity"],
            "required_features": [],
            "required_capabilities": [],
            "native_requirements": [],
            "node_profile": null
        }],
        "roots": ["ogma:brick-breaker-engine"],
        "runtime_imports": [{
            "from": "application",
            "specifier": "ogma:brick-breaker-engine",
            "imported_names": ["setLinearVelocity"]
        }],
        "native_module_references": [],
        "granted_capabilities": [],
        "enabled_native_requirements": [],
        "application_host": {
            "cargo_manifest": host_manifest,
            "host_package_manifest": host_manifest,
            "binary_target": "ogma-brick-breaker-test-host",
            "features": []
        }
    });
    fs::write(
        &module_graph,
        serde_json::to_vec_pretty(&module_graph_contents)
            .expect("serialize Brick Breaker EngineApi module graph"),
    )
    .expect("write Brick Breaker module graph");

    let compiler_revision = "a".repeat(40);
    let runtime_revision = "b".repeat(40);
    let build = Command::new(env!("CARGO_BIN_EXE_ogma"))
        .args([
            "build",
            source.to_str().expect("source path"),
            "--package-json",
            package_json.to_str().expect("package.json path"),
            "--lockfile",
            lockfile.to_str().expect("lockfile path"),
            "--target",
            "x86_64-unknown-linux-gnu",
            "--compiler-revision",
            &compiler_revision,
            "--runtime-revision",
            &runtime_revision,
            "--profile",
            "hybrid-candidate",
            "--runtime-profile-report",
            runtime_profile_report
                .to_str()
                .expect("runtime profile report"),
            "--runtime-profile",
            "hybrid-native-release",
            "--module-graph",
            module_graph.to_str().expect("module graph"),
            "-o",
            bundle.to_str().expect("bundle output"),
        ])
        .output()
        .expect("run hybrid-candidate application build");
    assert!(
        build.status.success(),
        "hybrid-candidate build failed: {}",
        String::from_utf8_lossy(&build.stderr)
    );
    let summary: Value = serde_json::from_slice(&build.stdout).expect("build summary");
    assert_eq!(summary["profile"], "hybrid-candidate");
    assert_eq!(summary["target"], "x86_64-unknown-linux-gnu");
    assert!(
        summary["native_functions"].as_u64().unwrap_or_default() >= 2,
        "the original native branch and extracted Brick Breaker numeric leaf must both be emitted: {summary}"
    );

    let hybrid_path = bundle.join("manifest.ogma.json");
    let hybrid: Value =
        serde_json::from_slice(&fs::read(&hybrid_path).expect("read OGM-68 manifest"))
            .expect("parse OGM-68 manifest");
    assert_eq!(hybrid["profile_mode"], "hybrid_candidate");
    assert_eq!(hybrid["backend_candidate"], "cranelift");
    assert_eq!(hybrid["build"]["production_backend_selected"], false);
    assert_eq!(hybrid["target"]["triple"], "x86_64-unknown-linux-gnu");
    assert_eq!(hybrid["target"]["support_status"], "host-proof-only");
    assert_eq!(
        hybrid["module_graph"]["included_modules"]
            .as_array()
            .map(Vec::len),
        Some(1),
        "the relocated hybrid bundle must include the Brick Breaker EngineApi Host Module"
    );
    let functions = hybrid["functions"]
        .as_array()
        .expect("hybrid function records");
    let selected_native_functions = functions
        .iter()
        .filter(|function| function["primary_path"]["kind"] == "native_aot")
        .filter_map(|function| function["function_name"].as_str())
        .collect::<Vec<_>>();
    assert!(
        selected_native_functions.contains(&"ogm63_source_branch"),
        "the source-branch function used by ogm63_native_dispatch must be selected as native AOT; selected={selected_native_functions:?}"
    );
    assert!(
        selected_native_functions.contains(&"brickBreakerPaddleRawVelocity"),
        "the extracted Brick Breaker paddle velocity leaf must be selected as native AOT; selected={selected_native_functions:?}"
    );
    assert!(
        functions
            .iter()
            .any(|function| function["primary_path"]["kind"] == "portable_interpreter"),
        "unsupported functions must retain OGMB fallback entries"
    );
    let native_objects = hybrid["native_objects"]
        .as_array()
        .expect("native object inventory");
    assert!(!native_objects.is_empty());
    for object in native_objects {
        let relative = object["relative_path"]
            .as_str()
            .expect("object relative path");
        assert!(
            bundle.join(relative).is_file(),
            "missing linked input object {relative}"
        );
    }
    let native_library = bundle.join("app.ogmb.d/native/libogma-app.so");
    assert!(native_library.is_file());
    let application: ApplicationManifest = serde_json::from_slice(
        &fs::read(bundle.join("application.ogma.json")).expect("application manifest"),
    )
    .expect("parse application manifest");
    application
        .validate_bundle(&bundle)
        .expect("validate hybrid application bundle");
    assert_eq!(application.execution_profile, "hybrid_candidate");
    assert!(
        application
            .runtime_sidecars
            .iter()
            .any(|sidecar| sidecar.path == "app.ogmb.d/native/libogma-app.so"),
        "the exact linked application library must be bound by the top-level application manifest"
    );

    assert!(
        !bundle.join("node_modules").exists(),
        "the hybrid bundle must not retain the source Node package installation"
    );
    assert!(
        !bundle.join("main.ts").exists(),
        "the hybrid bundle must contain compiled artifacts, not the original entry source"
    );

    // Relocate the completed bundle and remove every source/build input before launching.
    // This proves that native dispatch and portable fallback are self-contained in the
    // delivered application, rather than accidentally reading the original project tree.
    let relocated_bundle = directory.path().join("relocated-hybrid-dist");
    fs::rename(&bundle, &relocated_bundle).expect("relocate self-contained hybrid bundle");
    for source_input in [
        &source,
        &package_json,
        &lockfile,
        &runtime_profile_report,
        &module_graph,
    ] {
        fs::remove_file(source_input).expect("remove original hybrid build input");
    }
    application
        .validate_bundle(&relocated_bundle)
        .expect("validate relocated hybrid application bundle");

    let bundled_host = relocated_bundle.join(&application.runtime_host.path);
    let host_run = Command::new(&bundled_host)
        .args([
            "run",
            relocated_bundle
                .join("application.ogma.json")
                .to_str()
                .expect("relocated manifest path"),
        ])
        .env("PATH", "")
        .env("OGMA_REPORT_NATIVE_DISPATCH", "1")
        .env("OGMA_REPORT_NATIVE_DISPATCH_DETAILS", "1")
        .output()
        .expect("run relocated hybrid host without source inputs");
    assert!(
        host_run.status.success(),
        "bundled hybrid host failed: {}",
        String::from_utf8_lossy(&host_run.stderr)
    );
    let stdout = String::from_utf8_lossy(&host_run.stdout);
    let native_dispatches = stdout.lines().find_map(|line| {
        line.trim()
            .strip_prefix("OGMA_NATIVE_DISPATCHES=")
            .and_then(|value| value.parse::<u64>().ok())
    });
    let native_dispatches = native_dispatches.unwrap_or_default();
    assert!(
        native_dispatches >= 11,
        "the VM must invoke the original native branch, nine wrapper leaf calls and the full BrickBreakerGame.updatePaddle native leaf; stdout: {stdout}; stderr: {}",
        String::from_utf8_lossy(&host_run.stderr)
    );
    let host_summary = stdout
        .lines()
        .find(|line| line.starts_with("OGMA_BRICK_BREAKER_PHYSICS_CALLS="))
        .expect("the custom Rust host must report EngineApi physics callback observations");
    assert_eq!(
        host_summary, "OGMA_BRICK_BREAKER_PHYSICS_CALLS=11,ENTITY_ID=42,VX=-8,VY=0",
        "nine wrapper cases plus GameLifecycle.initialize and two update calls must dispatch through the EngineApi host ABI"
    );
    println!(
        "{}",
        pinned_brick_breaker_lifecycle_marker(native_dispatches)
    );
    println!(
        "OGM62_BRICK_BREAKER_NATIVE_HOST_SLICE_OK native_leaf=brickBreakerPaddleRawVelocity host_module=ogma:brick-breaker-engine host_calls=11 native_functions={} native_dispatches={} portable_wrapper=true boundary_guards=true",
        summary["native_functions"], native_dispatches
    );
}

#[test]
fn build_bundles_a_static_host_module_and_executes_its_esm_import_without_node() {
    let directory = TestDirectory::new();
    let package_json = directory.path().join("package.json");
    let lockfile = directory.path().join("pnpm-lock.yaml");
    let source = directory.path().join("main.mjs");
    let bundle = directory.path().join("dist");
    let runtime_profile_report = directory.path().join("runtime-profile-report.json");
    let module_graph = directory.path().join("module-graph.json");
    let host_manifest = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/application-host/Cargo.toml")
        .canonicalize()
        .expect("resolve test application host Cargo.toml");

    fs::write(
        &package_json,
        include_str!("../../../tests/node-compat/pnpm-fixture/package.json"),
    )
    .expect("write package.json");
    fs::write(
        &lockfile,
        include_str!("../../../tests/node-compat/pnpm-fixture/pnpm-lock.yaml"),
    )
    .expect("write pnpm lockfile");
    fs::write(
        &source,
        r#"
            import { add } from "ogma:test-host";
            export const result = add(40, 2);
        "#,
    )
    .expect("write application ESM entry");
    fs::write(
        &runtime_profile_report,
        r#"{
            "contractVersion": 1,
            "result": "PASS",
            "repositoryRevision": "cccccccccccccccccccccccccccccccccccccccc",
            "profilePlans": {
                "portable-interpreter-development": {
                    "buildMode": "development",
                    "executionBackend": "portable-interpreter",
                    "hostCompatibility": "none",
                    "includedComponents": ["host-abi", "host-module-registry", "runtime-core"],
                    "strippedComponents": ["native-aot-execution"],
                    "featureFlags": ["runtime.core", "runtime.host-abi", "runtime.host-modules"]
                }
            }
        }"#,
    )
    .expect("write validated Runtime profile report");

    let module_graph_contents = serde_json::json!({
        "format": "ogma.application-module-graph",
        "version": 1,
        "modules": [{
            "specifier": "ogma:test-host",
            "version": "1.0.0",
            "kind": "host",
            "dependencies": [],
            "exports": ["add"],
            "required_features": [],
            "required_capabilities": [],
            "native_requirements": [],
            "node_profile": null
        }],
        "roots": ["ogma:test-host"],
        "runtime_imports": [{
            "from": "application",
            "specifier": "ogma:test-host",
            "imported_names": ["add"]
        }],
        "native_module_references": [],
        "granted_capabilities": [],
        "enabled_native_requirements": [],
        "application_host": {
            "cargo_manifest": host_manifest,
            "host_package_manifest": host_manifest,
            "binary_target": "ogma-test-application-host",
            "features": []
        }
    });
    fs::write(
        &module_graph,
        serde_json::to_vec_pretty(&module_graph_contents)
            .expect("serialize application module graph"),
    )
    .expect("write application module graph");

    let compiler_revision = "a".repeat(40);
    let runtime_revision = "b".repeat(40);
    let build = Command::new(env!("CARGO_BIN_EXE_ogma"))
        .args([
            "build",
            source.to_str().expect("source path"),
            "--package-json",
            package_json.to_str().expect("package path"),
            "--lockfile",
            lockfile.to_str().expect("lockfile path"),
            "--target",
            env!("OGMA_CLI_TARGET_TRIPLE"),
            "--compiler-revision",
            &compiler_revision,
            "--runtime-revision",
            &runtime_revision,
            "--runtime-profile-report",
            runtime_profile_report.to_str().expect("profile path"),
            "--runtime-profile",
            "portable-interpreter-development",
            "--module-graph",
            module_graph.to_str().expect("module graph path"),
            "-o",
            bundle.to_str().expect("bundle path"),
        ])
        .output()
        .expect("run ogma build with a custom application host");
    assert!(
        build.status.success(),
        "application build failed (exit {:?}):\nstdout:\n{}\nstderr:\n{}",
        build.status.code(),
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );

    let summary: Value = serde_json::from_slice(&build.stdout).expect("build summary JSON");
    assert_eq!(summary["command"], "build");
    assert_eq!(summary["profile"], "interpreter-only");
    let manifest: ApplicationManifest = serde_json::from_slice(
        &fs::read(bundle.join("application.ogma.json")).expect("read application manifest"),
    )
    .expect("parse application manifest");
    let hybrid_manifest: Value = serde_json::from_slice(
        &fs::read(bundle.join("manifest.ogma.json")).expect("read OGM-68 Hybrid Manifest"),
    )
    .expect("parse OGM-68 Hybrid Manifest");
    assert_eq!(
        hybrid_manifest["module_graph"]["included_modules"]
            .as_array()
            .map(Vec::len),
        Some(1),
        "the packaged Hybrid Manifest must record the selected static Host Module closure"
    );
    manifest
        .validate_bundle(&bundle)
        .expect("validate self-contained application bundle");
    assert_eq!(
        manifest.runtime_host.path,
        if env!("OGMA_CLI_TARGET_TRIPLE").contains("windows") {
            "ogma-host.exe"
        } else {
            "ogma-host"
        }
    );
    assert_eq!(manifest.execution_profile, "interpreter_only");
    assert!(
        manifest
            .runtime_sidecars
            .iter()
            .any(|reference| reference.path == "app.ogmb.d/unit.json")
    );
    assert!(
        !bundle.join("node_modules").exists(),
        "a clean application bundle must not embed Node package installations"
    );
    assert!(
        !bundle.join("main.mjs").exists(),
        "the application host must execute the verified OGMB graph, not reopen source"
    );

    // Remove all source-side build inputs before running the target executable.
    fs::remove_file(&source).expect("remove application source");
    fs::remove_file(&package_json).expect("remove package manifest");
    fs::remove_file(&lockfile).expect("remove package lockfile");
    fs::remove_file(&module_graph).expect("remove application graph config");
    fs::remove_file(&runtime_profile_report).expect("remove profile report");

    let bundled_host = bundle.join(&manifest.runtime_host.path);
    let run = Command::new(&bundled_host)
        .arg(bundle.join("application.ogma.json"))
        .current_dir(directory.path())
        .output()
        .expect("launch bundled custom Rust host without Node tooling");
    assert!(
        run.status.success(),
        "bundled application failed (exit {:?}):\nstdout:\n{}\nstderr:\n{}",
        run.status.code(),
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
    let result: Value = serde_json::from_slice(&run.stdout).expect("application execution JSON");
    assert_eq!(result["completion"], "evaluated");
    assert_eq!(result["exports"]["result"], 42.0);
}

#[test]
fn build_compiles_bare_pnpm_esm_imports_into_a_self_contained_module_graph() {
    let directory = TestDirectory::new();
    let package_json = directory.path().join("package.json");
    let lockfile = directory.path().join("pnpm-lock.yaml");
    let source = directory.path().join("main.mjs");
    let bundle = directory.path().join("bare-package-dist");
    let node_modules = directory.path().join("node_modules");
    let fixture_node_modules = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/node-compat/pnpm-fixture/node_modules")
        .canonicalize()
        .expect("resolve pinned pnpm isolated node_modules fixture");

    fs::write(
        &package_json,
        include_str!("../../../tests/node-compat/pnpm-fixture/package.json"),
    )
    .expect("write pinned package.json");
    fs::write(
        &lockfile,
        include_str!("../../../tests/node-compat/pnpm-fixture/pnpm-lock.yaml"),
    )
    .expect("write pinned pnpm lockfile");

    copy_node_modules_tree(&fixture_node_modules, &node_modules)
        .expect("copy authorized pnpm isolated node_modules fixture into a real project directory");

    // Keep the pinned package manifests, lockfile identities and pnpm transitive
    // symlink topology, but replace upstream JS bodies with a tiny supported ESM
    // consumer pair. This test targets resolver/graph packaging, not broad package
    // compatibility for every construct in the upstream strip-ansi implementation.
    fs::write(
        node_modules.join(".pnpm/strip-ansi@7.1.0/node_modules/strip-ansi/index.js"),
        r#"import { double } from "ansi-regex";
export default function stripAnsi(value) { return double(value); }
"#,
    )
    .expect("write supported root package ESM fixture");
    fs::write(
        node_modules.join(".pnpm/ansi-regex@6.2.2/node_modules/ansi-regex/index.js"),
        r#"export function double(value) { return value * 2; }
"#,
    )
    .expect("write supported transitive package ESM fixture");

    fs::write(
        &source,
        r#"
            import stripAnsi from "strip-ansi";
            export const result = stripAnsi(21);
        "#,
    )
    .expect("write application importing a locked ESM package");

    let compiler_revision = "e".repeat(40);
    let runtime_revision = "f".repeat(40);
    let build = Command::new(env!("CARGO_BIN_EXE_ogma"))
        .args([
            "build",
            source.to_str().expect("source path"),
            "--package-json",
            package_json.to_str().expect("package path"),
            "--lockfile",
            lockfile.to_str().expect("lockfile path"),
            "--target",
            env!("OGMA_CLI_TARGET_TRIPLE"),
            "--compiler-revision",
            &compiler_revision,
            "--runtime-revision",
            &runtime_revision,
            "-o",
            bundle.to_str().expect("bundle path"),
        ])
        .output()
        .expect("build package-import application");
    assert!(
        build.status.success(),
        "bare package ESM build failed (exit {:?}):\nstdout:\n{}\nstderr:\n{}",
        build.status.code(),
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );

    let summary: Value = serde_json::from_slice(&build.stdout).expect("build summary JSON");
    let entry = summary["entry_artifact"].as_str().expect("entry artifact");

    let manifest: ApplicationManifest = serde_json::from_slice(
        &fs::read(bundle.join("application.ogma.json")).expect("read application manifest"),
    )
    .expect("parse application manifest");
    manifest
        .validate_bundle(&bundle)
        .expect("validate bare package application bundle");
    let unit: Value = serde_json::from_slice(
        &fs::read(bundle.join("app.ogmb.d/unit.json")).expect("read compiled unit sidecar"),
    )
    .expect("parse compiled unit sidecar");
    let resolved_specifiers = unit["resolved_requests"]
        .as_array()
        .expect("resolved module requests")
        .iter()
        .filter_map(|request| request["specifier"].as_str())
        .collect::<std::collections::BTreeSet<_>>();
    assert!(resolved_specifiers.contains("strip-ansi"));
    assert!(resolved_specifiers.contains("ansi-regex"));
    assert!(
        !bundle.join("node_modules").exists(),
        "the packaged module graph must not require installed node_modules"
    );

    // Remove every package-resolution input before executing the compiled graph.
    fs::remove_file(&source).expect("remove application source");
    fs::remove_file(&package_json).expect("remove package manifest");
    fs::remove_file(&lockfile).expect("remove package lockfile");
    fs::remove_dir_all(&node_modules).expect("remove node_modules fixture tree");

    let run = Command::new(env!("CARGO_BIN_EXE_ogma"))
        .args(["run", entry])
        .current_dir(directory.path())
        .output()
        .expect("run the compiled bare-package ESM graph");
    assert!(
        run.status.success(),
        "bare package ESM execution failed (exit {:?}):\nstdout:\n{}\nstderr:\n{}",
        run.status.code(),
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
    let result: Value = serde_json::from_slice(&run.stdout).expect("Runtime execution report");
    assert_eq!(result["completion"], "evaluated");
    assert_eq!(result["exports"]["result"], 42.0);
    assert_eq!(
        result["modules"].as_array().map(Vec::len),
        Some(3),
        "entry, strip-ansi and its transitive ansi-regex ESM dependency must be compiled"
    );
}

#[test]
fn build_bundles_selected_jolt_wasm_asset_closure_and_license_provenance() {
    let fixture_root =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/node-compat/pnpm-fixture");
    let fixture_node_modules = fixture_root
        .join("node_modules")
        .canonicalize()
        .expect("resolve materialized pnpm fixture");
    let package_root = fixture_node_modules
        .join("jolt-physics")
        .canonicalize()
        .expect("resolve pinned jolt-physics package");
    let package_manifest: Value = serde_json::from_slice(
        &fs::read(package_root.join("package.json")).expect("read Jolt package manifest"),
    )
    .expect("parse Jolt package manifest");
    let package_json_contents =
        include_str!("../../../tests/node-compat/pnpm-fixture/package.json");
    let lockfile_contents = include_str!("../../../tests/node-compat/pnpm-fixture/pnpm-lock.yaml");
    let pnpm_plan = PnpmLockfile::parse(lockfile_contents)
        .expect("parse pinned pnpm lockfile")
        .build_plan(
            package_json_contents,
            &PnpmPlanOptions::release(env!("OGMA_CLI_TARGET_TRIPLE")),
        )
        .expect("build pinned pnpm dependency closure");
    let jolt_package = pnpm_plan
        .packages
        .iter()
        .find(|package| package.name == "jolt-physics")
        .expect("Jolt must be part of the pnpm package closure");
    assert_eq!(jolt_package.version, "1.1.2");
    let tarball_integrity = jolt_package
        .integrity
        .as_deref()
        .expect("Jolt tarball integrity in pnpm lockfile");
    assert_eq!(
        tarball_integrity,
        "sha512-rkwIYyagu1O7Kl4LbeUcfoYDKAHXcBl6KuJEXjGLcPWTrWO81sCB5IOMnMkiIjpgr+HnVqcAySAKnYlVW5mKXg=="
    );
    assert_eq!(package_manifest["name"], "jolt-physics");
    assert_eq!(package_manifest["version"], "1.1.2");
    assert_eq!(package_manifest["license"], "MIT");
    assert_eq!(
        package_manifest["repository"],
        "https://github.com/jrouwe/JoltPhysics.js.git"
    );
    assert_eq!(package_manifest["type"], "module");

    let license_bytes = fs::read(package_root.join("LICENSE")).expect("read Jolt MIT license");
    assert!(
        license_bytes.starts_with(b"MIT License"),
        "the published package must carry its MIT license text"
    );
    let license_relative = "third-party/licenses/jolt-physics-1.1.2/LICENSE";
    let license_reference = ApplicationArtifactReference::from_bytes(
        format!("assets/{license_relative}"),
        &license_bytes,
    )
    .expect("create integrity reference for the Jolt license");

    type SelectedJoltVariant = (
        &'static str,
        &'static str,
        &'static [(&'static str, &'static str)],
    );
    let variants: [SelectedJoltVariant; 2] = [
        (
            "wasm-compat",
            "jolt-physics/wasm-compat",
            &[(
                "dist/jolt-physics.wasm-compat.js",
                "jolt-physics/wasm-compat/jolt-physics.wasm-compat.js",
            )],
        ),
        (
            "wasm",
            "jolt-physics/wasm",
            &[
                (
                    "dist/jolt-physics.wasm.js",
                    "jolt-physics/wasm/jolt-physics.wasm.js",
                ),
                (
                    "dist/jolt-physics.wasm.wasm",
                    "jolt-physics/wasm/jolt-physics.wasm.wasm",
                ),
            ],
        ),
    ];

    for (variant, specifier, selected_files) in variants {
        let directory = TestDirectory::new();
        let project = directory.path().join("project");
        fs::create_dir_all(&project).expect("create temporary package project");
        let package_json = project.join("package.json");
        let lockfile = project.join("pnpm-lock.yaml");
        let source = project.join("main.mjs");
        let assets = project.join("asset-input");
        let bundle = project.join("bundle");
        fs::write(&package_json, package_json_contents).expect("write package.json");
        fs::write(&lockfile, lockfile_contents).expect("write pnpm lockfile");
        fs::write(&source, "export const result = 42;\n").expect("write application entry");

        let mut provenance_files = Vec::new();
        let mut expected_asset_paths = std::collections::BTreeSet::new();
        let mut selected_source_references = Vec::new();
        for (package_relative, bundle_relative) in selected_files {
            let source_path = package_root.join(package_relative);
            let source_bytes = fs::read(&source_path).unwrap_or_else(|error| {
                panic!("read {package_relative} from pinned package: {error}")
            });
            selected_source_references.push(
                ApplicationArtifactReference::from_bytes(
                    format!("assets/{bundle_relative}"),
                    &source_bytes,
                )
                .expect("create reference for selected package file"),
            );
            let destination = assets.join(bundle_relative);
            fs::create_dir_all(destination.parent().expect("asset parent"))
                .expect("create selected variant asset directory");
            fs::copy(&source_path, &destination).unwrap_or_else(|error| {
                panic!("copy {package_relative} into selected closure: {error}")
            });
            provenance_files.push(bundle_relative);
            expected_asset_paths.insert(format!("assets/{bundle_relative}"));
        }

        let bundled_license = assets.join(license_relative);
        fs::create_dir_all(bundled_license.parent().expect("license parent"))
            .expect("create third-party license directory");
        fs::copy(package_root.join("LICENSE"), &bundled_license)
            .expect("stage the upstream MIT license");
        expected_asset_paths.insert(format!("assets/{license_relative}"));

        let provenance_relative = "third-party/provenance/jolt-physics-1.1.2.json";
        let provenance_path = assets.join(provenance_relative);
        fs::create_dir_all(provenance_path.parent().expect("provenance parent"))
            .expect("create third-party provenance directory");
        let provenance = json!({
            "schema": "ogma.third-party-provenance/1",
            "package": {
                "name": package_manifest["name"],
                "version": package_manifest["version"],
                "repository": package_manifest["repository"],
                "license": package_manifest["license"],
                "tarball_integrity": tarball_integrity
            },
            "selected_variant": {
                "specifier": specifier,
                "files": provenance_files
            },
            "license_file": {
                "path": license_relative,
                "sha256": license_reference.sha256
            }
        });
        fs::write(
            &provenance_path,
            serde_json::to_vec_pretty(&provenance).expect("serialize Jolt provenance"),
        )
        .expect("write selected-variant provenance");
        expected_asset_paths.insert(format!("assets/{provenance_relative}"));

        let compiler_revision = "a".repeat(40);
        let runtime_revision = "b".repeat(40);
        let build = Command::new(env!("CARGO_BIN_EXE_ogma"))
            .args([
                "build",
                source.to_str().expect("source path"),
                "--package-json",
                package_json.to_str().expect("package.json path"),
                "--lockfile",
                lockfile.to_str().expect("lockfile path"),
                "--target",
                env!("OGMA_CLI_TARGET_TRIPLE"),
                "--compiler-revision",
                &compiler_revision,
                "--runtime-revision",
                &runtime_revision,
                "--assets",
                assets.to_str().expect("selected Jolt asset directory"),
                "-o",
                bundle.to_str().expect("bundle output path"),
            ])
            .output()
            .expect("build application with selected Jolt assets");
        assert!(
            build.status.success(),
            "Jolt {variant} asset bundle failed (exit {:?}):\nstdout:\n{}\nstderr:\n{}",
            build.status.code(),
            String::from_utf8_lossy(&build.stdout),
            String::from_utf8_lossy(&build.stderr)
        );

        let application_manifest: ApplicationManifest = serde_json::from_slice(
            &fs::read(bundle.join("application.ogma.json"))
                .expect("read application bundle manifest"),
        )
        .expect("parse application bundle manifest");
        application_manifest
            .validate_bundle(&bundle)
            .expect("verify selected Jolt asset bundle");
        let actual_asset_paths = application_manifest
            .assets
            .iter()
            .map(|asset| asset.path.clone())
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(
            actual_asset_paths, expected_asset_paths,
            "only the selected {variant} glue/assets plus its license and provenance belong in the bundle"
        );
        for expected_reference in selected_source_references
            .iter()
            .chain([&license_reference])
        {
            let bundled_reference = application_manifest
                .assets
                .iter()
                .find(|asset| asset.path == expected_reference.path)
                .expect("selected package/license file is bound by the application manifest");
            assert_eq!(
                bundled_reference, expected_reference,
                "the bundle manifest must bind the exact source bytes for {}",
                expected_reference.path
            );
        }

        let build_plan: Value = serde_json::from_slice(
            &fs::read(bundle.join("pnpm-build-plan.json")).expect("read bundled pnpm plan"),
        )
        .expect("parse bundled pnpm plan");
        let bundled_jolt = build_plan["packages"]
            .as_array()
            .expect("pnpm package closure")
            .iter()
            .find(|package| package["name"] == "jolt-physics")
            .expect("bundled pnpm graph contains Jolt");
        assert_eq!(bundled_jolt["version"], "1.1.2");
        assert_eq!(bundled_jolt["integrity"], tarball_integrity);
        assert_eq!(
            application_manifest.package_graph.package_count,
            pnpm_plan.packages.len()
        );

        let bundled_provenance: Value = serde_json::from_slice(
            &fs::read(bundle.join("assets").join(provenance_relative))
                .expect("read bundled Jolt provenance"),
        )
        .expect("parse bundled Jolt provenance");
        assert_eq!(bundled_provenance["package"]["name"], "jolt-physics");
        assert_eq!(bundled_provenance["package"]["version"], "1.1.2");
        assert_eq!(bundled_provenance["package"]["license"], "MIT");
        assert_eq!(
            bundled_provenance["package"]["repository"],
            "https://github.com/jrouwe/JoltPhysics.js.git"
        );
        assert_eq!(
            bundled_provenance["package"]["tarball_integrity"],
            tarball_integrity
        );
        assert_eq!(
            bundled_provenance["selected_variant"]["specifier"],
            specifier
        );
        assert_eq!(
            bundled_provenance["license_file"]["sha256"],
            license_reference.sha256
        );

        for reference in &application_manifest.assets {
            let bytes = fs::read(bundle.join(&reference.path))
                .unwrap_or_else(|error| panic!("read bundled asset {}: {error}", reference.path));
            let recomputed = ApplicationArtifactReference::from_bytes(&reference.path, &bytes)
                .expect("recompute application asset integrity");
            assert_eq!(
                &recomputed, reference,
                "application manifest must bind exact size/SHA-256 for {}",
                reference.path
            );
        }

        match variant {
            "wasm-compat" => {
                assert!(
                    actual_asset_paths
                        .iter()
                        .any(|path| path.ends_with("jolt-physics.wasm-compat.js"))
                );
                assert!(
                    !actual_asset_paths
                        .iter()
                        .any(|path| path.ends_with(".wasm")),
                    "wasm-compat must not ship the separate-file WASM sidecar"
                );
                assert!(
                    !actual_asset_paths
                        .iter()
                        .any(|path| path.ends_with("jolt-physics.wasm.js")),
                    "wasm-compat must not ship the separate-file glue"
                );
            }
            "wasm" => {
                assert!(
                    actual_asset_paths
                        .iter()
                        .any(|path| path.ends_with("jolt-physics.wasm.js"))
                );
                assert!(
                    actual_asset_paths
                        .iter()
                        .any(|path| path.ends_with("jolt-physics.wasm.wasm"))
                );
                assert!(
                    !actual_asset_paths
                        .iter()
                        .any(|path| path.ends_with("wasm-compat.js")),
                    "wasm must not ship the embedded-payload glue"
                );
            }
            _ => unreachable!("the test owns exactly the two single-thread variants"),
        }

        for selected_asset in application_manifest
            .assets
            .iter()
            .filter(|asset| asset.path.ends_with(".js") || asset.path.ends_with(".wasm"))
        {
            let selected_asset_path = bundle.join(&selected_asset.path);
            let selected_asset_bytes =
                fs::read(&selected_asset_path).expect("read selected Jolt asset");
            fs::remove_file(&selected_asset_path).expect("remove selected Jolt asset");
            assert!(
                application_manifest.validate_bundle(&bundle).is_err(),
                "bundle validation must reject missing selected Jolt asset {}",
                selected_asset.path
            );
            fs::write(&selected_asset_path, &selected_asset_bytes)
                .expect("restore selected Jolt asset after missing-file check");
            application_manifest
                .validate_bundle(&bundle)
                .expect("restored selected Jolt asset integrity");
            fs::write(&selected_asset_path, b"tampered Jolt asset")
                .expect("corrupt selected Jolt asset");
            assert!(
                application_manifest.validate_bundle(&bundle).is_err(),
                "bundle validation must reject corrupted selected Jolt asset {}",
                selected_asset.path
            );
            fs::write(&selected_asset_path, &selected_asset_bytes)
                .expect("restore selected Jolt asset after digest check");
            application_manifest
                .validate_bundle(&bundle)
                .expect("restored selected Jolt asset digest");
        }

        let relocated = directory.path().join("relocated-application");
        fs::rename(&bundle, &relocated).expect("relocate completed application bundle");
        fs::remove_dir_all(&project).expect("remove source project and staged package inputs");
        application_manifest
            .validate_bundle(&relocated)
            .expect("relocated bundle validates without source package inputs");

        let bundled_host = relocated.join(&application_manifest.runtime_host.path);
        let run = Command::new(&bundled_host)
            .args([
                "run",
                relocated
                    .join("application.ogma.json")
                    .to_str()
                    .expect("relocated application manifest path"),
            ])
            .current_dir(&relocated)
            .env("PATH", "")
            .output()
            .expect("run relocated bundle without source assets or Node tooling");
        assert!(
            run.status.success(),
            "relocated {variant} package bundle failed (exit {:?}):\nstdout:\n{}\nstderr:\n{}",
            run.status.code(),
            String::from_utf8_lossy(&run.stdout),
            String::from_utf8_lossy(&run.stderr)
        );
        let execution: Value =
            serde_json::from_slice(&run.stdout).expect("parse relocated bundle execution report");
        assert_eq!(execution["completion"], "evaluated");
        assert_eq!(execution["exports"]["result"], 42.0);
    }
}
