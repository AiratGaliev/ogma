//! Integration tests for package dependency planning through the public CLI.

use ogma_packaging::ApplicationManifest;
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_TEMP: AtomicU64 = AtomicU64::new(1);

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

fn run_cli(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_ogma"))
        .args(args)
        .output()
        .expect("run Ogma CLI")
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
        "x86_64-unknown-linux-gnu",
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
    assert_eq!(plan["roots"].as_array().map(Vec::len), Some(2));
    assert_eq!(plan["packages"].as_array().map(Vec::len), Some(4));
    assert_eq!(plan["edges"].as_array().map(Vec::len), Some(4));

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
    assert_eq!(summary["packages"], 4);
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
fn build_creates_a_verified_interpreter_bundle_that_runs_without_node_tooling() {
    let directory = TestDirectory::new();
    let package_json = directory.path().join("package.json");
    let lockfile = directory.path().join("pnpm-lock.yaml");
    let source = directory.path().join("main.js");
    let bundle = directory.path().join("dist");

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
            "x86_64-unknown-linux-gnu",
            "--compiler-revision",
            &compiler_revision,
            "--runtime-revision",
            &runtime_revision,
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
    assert_eq!(summary["target"], "x86_64-unknown-linux-gnu");
    assert_eq!(summary["portable_artifacts"], 2);
    assert_eq!(summary["packages"], 4);
    assert_eq!(summary["dependencies"], 4);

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
        "x86_64-unknown-linux-gnu"
    );
    assert_eq!(application_manifest.execution_profile, "interpreter_only");
    assert_eq!(
        application_manifest.package_graph.lockfile_sha256,
        build_plan["lockfile_sha256"]
    );
    assert_eq!(application_manifest.package_graph.package_count, 4);
    assert_eq!(application_manifest.lifecycle.execution, "never");
    assert!(application_manifest.runtime_sidecars.len() >= 2);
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

    assert!(bundle.join("package.json").is_file());
    assert!(bundle.join("run.cmd").is_file());
    assert!(bundle.join("run.sh").is_file());
    assert!(!bundle.join("node_modules").exists());
    let launcher = fs::read_to_string(bundle.join("run.cmd")).expect("read Windows launcher");
    assert!(launcher.contains("ogma run"));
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

    let entry_artifact = summary["entry_artifact"]
        .as_str()
        .expect("entry artifact path");
    let run = run_cli(&["run", entry_artifact]);
    assert!(
        run.status.success(),
        "bundled OGMB did not execute: {}",
        String::from_utf8_lossy(&run.stderr)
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
            "x86_64-unknown-linux-gnu",
            "--compiler-revision",
            &compiler_revision,
            "--runtime-revision",
            &runtime_revision,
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
            "x86_64-unknown-linux-gnu",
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
        "x86_64-unknown-linux-gnu",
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
            .contains("production Native AOT is not enabled")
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
        "x86_64-unknown-linux-gnu",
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
            "x86_64-unknown-linux-gnu",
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
