from __future__ import annotations

import argparse
import hashlib
import json
import shutil
import sys
from pathlib import Path
from typing import Any

ROOT = Path(__file__).resolve().parents[2]
MANIFEST_PATH = Path(__file__).with_name("manifest.json")
REPORT_SCHEMA = "ogma.ogm71-interpreter-aot-equivalence"


class VerificationError(RuntimeError):
    """Raised when a required OGM-71 evidence invariant is not satisfied."""


def require(condition: bool, message: str) -> None:
    if not condition:
        raise VerificationError(message)


def load_json(path: Path) -> dict[str, Any]:
    try:
        value = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as error:
        raise VerificationError(f"cannot read JSON report {path}: {error}") from error
    require(isinstance(value, dict), f"JSON report must be an object: {path}")
    return value


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def repository_file(relative_path: str) -> Path:
    candidate = (ROOT / relative_path).resolve()
    try:
        candidate.relative_to(ROOT.resolve())
    except ValueError as error:
        raise VerificationError(f"manifest path escapes repository: {relative_path}") from error
    require(candidate.is_file(), f"required regression input is missing: {relative_path}")
    return candidate


def validate_manifest(manifest: dict[str, Any], target_triple: str) -> None:
    require(manifest.get("task") == "OGM-71", "manifest task must be OGM-71")
    require(manifest.get("schema") == "ogma.ogm71-equivalence-manifest", "unknown OGM-71 manifest schema")
    require(manifest.get("core_ir_contract") == "ogma.core-ir/1.0.0", "OGM-71 Core IR contract version changed")
    require(manifest.get("production_backend_decision") == "NO_GO", "production backend decision changed; re-evaluate the target policy")
    require(manifest.get("production_backend") is None, "OGM-71 must not select a production backend")
    require(manifest.get("product_supported_targets") == [], "product target matrix must remain empty while OGM-62 is NO-GO")
    proof_target = manifest.get("proof_target", {})
    require(proof_target.get("triple") == target_triple, "requested target is not the declared proof target")
    require(proof_target.get("classification") == "experimental-proof-only", "proof target must not be presented as product support")
    target_policy = manifest.get("target_policy", {})
    require(target_policy.get("unlisted_target_status") == "unsupported-or-unverified", "unlisted target policy must fail closed")

    backend_ids = {item.get("id") for item in manifest.get("candidate_backends", [])}
    require(backend_ids == {"cranelift", "llvm"}, "expected exactly the two existing experimental candidate adapters")
    for item in manifest["candidate_backends"]:
        require(item.get("classification") == "experimental-candidate", f"{item.get('id')} must remain an experimental candidate")
        profile = item.get("optimization_profile", {})
        require(profile.get("goal") == "throughput", f"{item.get('id')} optimization goal is not recorded")
        require(bool(profile.get("codegen_settings")), f"{item.get('id')} codegen settings are missing")

    core_ir_cases = manifest.get("canonical_core_ir_corpus", [])
    require(len(core_ir_cases) == 5, "the OGM-31 canonical Core IR corpus must contain five pinned fixtures")
    require(len({item.get("id") for item in core_ir_cases}) == len(core_ir_cases), "Core IR fixture IDs must be unique")
    dual_manifest = load_json(repository_file("benchmarks/dual-backend/manifest.json"))
    expected_corpus = {
        item["id"]: (item["source"], item["core_ir"])
        for item in dual_manifest.get("source_fixtures", [])
    }
    declared_corpus = {
        item["id"]: (item["source"], item["core_ir"])
        for item in core_ir_cases
    }
    require(declared_corpus == expected_corpus, "OGM-71 corpus differs from the executable OGM-31 manifest")
    source_cases = manifest.get("source_compiler_corpus", [])
    require(any(item.get("function") == "ogm63_source_branch" for item in source_cases), "source-compiled OGM-63 fixture is missing")
    ci_policy = manifest.get("ci_policy", {})
    require(ci_policy.get("full_test262_on_topic_pr") is False, "full Test262 must remain outside the topic PR lane")
    require(ci_policy.get("full_differential_suite_on_topic_pr") is False, "broad differential testing must remain outside the topic PR lane")


def validate_dual_backend_report(
    report: dict[str, Any], target_triple: str, manifest: dict[str, Any]
) -> dict[str, Any]:
    require(report.get("task") == "OGM-31", "expected the OGM-31 shared-Core-IR execution proof")
    require(report.get("target") == target_triple, "OGM-31 native target differs from the OGM-71 proof target")
    observations = report.get("differential_observations", {})
    require(observations.get("all_equal") is True, "OGM-31 interpreter/native observations are not equivalent")
    require(observations.get("portable_register") == observations.get("portable_stack"), "portable stack and register observations differ")
    require(report.get("portable_bytecode", {}).get("stack_register_observations_equal") is True, "portable stack/register verification flag is false")

    expected_fixtures = {
        item["id"]: (item["source"], item["core_ir"])
        for item in manifest["canonical_core_ir_corpus"]
    }
    fixtures = report.get("source_fixtures", [])
    require(len(fixtures) == len(expected_fixtures), "OGM-31 report does not contain the complete canonical fixture corpus")
    actual_fixtures = {item.get("id"): item for item in fixtures}
    require(set(actual_fixtures) == set(expected_fixtures), "OGM-31 report fixture IDs differ from the OGM-71 manifest")
    for fixture_id, (source_path, core_ir_path) in expected_fixtures.items():
        fixture = actual_fixtures[fixture_id]
        require(fixture.get("source") == source_path, f"{fixture_id} source path differs from the pinned corpus")
        require(fixture.get("core_ir") == core_ir_path, f"{fixture_id} Core IR path differs from the pinned corpus")
        require(
            fixture.get("source_sha256") == sha256_file(repository_file(source_path)),
            f"{fixture_id} source hash does not match the checked-out input",
        )
        require(
            fixture.get("core_ir_sha256") == sha256_file(repository_file(core_ir_path)),
            f"{fixture_id} Core IR hash does not match the checked-out input",
        )

    native_backends = report.get("native_backends", {})
    require(set(native_backends) == {"cranelift", "llvm"}, "OGM-31 report must contain Cranelift and LLVM candidate runs")
    for name, item in native_backends.items():
        require(observations.get(name) == observations.get("portable_register"), f"{name} top-level differential observations differ from the portable interpreter")
        require(item.get("semantic_observations") == observations.get(name), f"{name} backend report and top-level observations disagree")
        native_object = item.get("native_object", {})
        require(native_object.get("format") == "ELF relocatable object (.o)", f"{name} did not emit the proof-target object format")
        require(int(native_object.get("bytes", 0)) > 0, f"{name} native object is empty")
        integration = item.get("runtime_integration", {})
        require(integration.get("ogm19_abi_v1_negotiated") is True, f"{name} did not validate the versioned host ABI")
        require(integration.get("ogm32_aot_host_calls", {}).get("aot_abi_v1_validated") is True, f"{name} AOT host-call ABI evidence is incomplete")
        helper_calls = item.get("runtime_helper_calls", {})
        require(bool(helper_calls) and all(int(value) > 0 for value in helper_calls.values()), f"{name} helper-call boundaries were not measured")

    acceptance = report.get("acceptance", {})
    require(bool(acceptance) and all(value is True for value in acceptance.values()), "OGM-31 acceptance report contains an unverified criterion")
    negative = report.get("negative_cases", {})
    require(negative.get("tampered_ogmb", {}).get("rejected") is True, "tampered portable bytecode was not rejected")
    fallback = negative.get("unsupported_aot_operations_fail_closed", {})
    require(fallback.get("verified") is True, "unsupported AOT operations did not fail closed")
    require(fallback.get("fallback_selected") == "portable-register-bytecode-interpreter", "unsupported AOT fallback changed unexpectedly")
    top_level_fallback = report.get("unsupported_aot_fallback", {})
    require(top_level_fallback.get("aot_outcome") == "unsupported", "unsupported property operations were not classified as AOT-ineligible")
    require(
        top_level_fallback.get("unsupported_operations") == ["js.get_property", "js.set_property"],
        "unsupported AOT operation set differs from the existing backend manifest",
    )
    require(
        top_level_fallback.get("selected_fallback") == "portable-register-bytecode-interpreter",
        "property access did not select the portable register interpreter",
    )
    require(top_level_fallback.get("stack_register_equivalence") is True, "portable property fallback is not equivalent across interpreters")
    require(top_level_fallback.get("observed") == top_level_fallback.get("expected"), "portable property fallback result differs from its expected result")

    return {
        "fixture_count": len(fixtures),
        "portable_stack_register_equal": True,
        "all_native_candidates_equal_interpreter": True,
        "candidate_backends": sorted(native_backends),
        "negative_bytecode_and_fallback_checks": True,
    }


def validate_native_build_report(
    report: dict[str, Any], target_triple: str, manifest: dict[str, Any]
) -> dict[str, Any]:
    require(report.get("task") == "OGM-30", "expected the OGM-30 native candidate build report")
    require(report.get("native_target_triple") == target_triple, "native build report target does not match the proof target")
    optimization_goal = report.get("optimization_goal")
    require(optimization_goal == "throughput", f"unexpected OGM-31 optimization goal: {optimization_goal!r}")
    build_configuration = report.get("build_configuration")
    require(isinstance(build_configuration, str) and build_configuration.strip(), "native build configuration is missing")
    require(bool(report.get("rustc")), "Rust compiler version is missing from native build report")
    require(bool(report.get("llvm")), "LLVM version is missing from native build report")
    require(bool(report.get("clang")), "Clang version is missing from native build report")
    require(report.get("host_arch") == "x86_64", "native build report architecture is not x86_64")
    require(str(report.get("os", "")).startswith("Linux"), "native build report operating system is not Linux")
    require("Cranelift opt_level=speed" in build_configuration, "Cranelift throughput profile was not applied")
    require("LLVM OptimizationLevel::Default" in build_configuration, "LLVM throughput profile was not applied")
    require("PIC" in build_configuration, "position-independent native object mode is not recorded")
    require(bool(report.get("llvm_target_cpu")), "LLVM target CPU is missing from native build report")
    require(report.get("llvm_target_features") is not None, "LLVM target features are missing from native build report")
    cranelift = report.get("cranelift")
    llvm_backend = report.get("llvm_backend")
    require(isinstance(cranelift, dict), "Cranelift build report is missing")
    require(isinstance(llvm_backend, dict), "LLVM build report is missing")
    for backend_name, backend_report in (("Cranelift", cranelift), ("LLVM", llvm_backend)):
        require(bool(backend_report.get("native_object_path")), f"{backend_name} native object path is missing")
        require(int(backend_report.get("object_bytes", 0)) > 0, f"{backend_name} native object is empty")
        require(int(backend_report.get("shared_library_bytes", 0)) > 0, f"{backend_name} linked shared library is empty")

    profiles = {item["id"]: item["optimization_profile"] for item in manifest["candidate_backends"]}
    return {
        "target_triple": target_triple,
        "optimization_goal": optimization_goal,
        "build_configuration": build_configuration,
        "toolchains": {
            "rustc": report["rustc"],
            "llvm": report["llvm"],
            "llvm_target_cpu": report["llvm_target_cpu"],
            "llvm_target_features": report["llvm_target_features"],
            "clang": report["clang"],
            "host_arch": report["host_arch"],
            "os": report["os"],
        },
        "candidate_profiles": profiles,
    }


def validate_source_lowering_report(
    report: dict[str, Any], manifest: dict[str, Any], target_triple: str
) -> dict[str, Any]:
    require(report.get("task") == "OGM-63", "expected the OGM-63 source-generated lowering proof")
    target = report.get("target", {})
    require(target.get("architecture") == "x86_64", "OGM-63 source lowering ran on a different CPU architecture")
    require(target.get("operating_system") == "linux", "OGM-63 source lowering ran on a different operating system")
    require(target.get("rust_host_triple") == target_triple, "OGM-63 source lowering target triple does not match the proof target")
    decision = report.get("decision", {})
    require(decision.get("production_backend") is None, "source proof must not imply a selected production backend")
    require(decision.get("production_codegen_crate_added") is False, "experimental proof must not add a production codegen crate")
    require(decision.get("portable_ogmb_interpreter_remains_semantic_oracle") is True, "portable interpreter is not recorded as semantic oracle")

    expected_source = next(item for item in manifest["source_compiler_corpus"] if item["function"] == "ogm63_source_branch")
    source_function = next(
        (item for item in report.get("native_functions", []) if item.get("function") == expected_source["function"]),
        None,
    )
    require(source_function is not None, "source-generated JavaScript function was not included in native lowering evidence")
    require(source_function.get("same_backend_neutral_plan_used_by_both_candidates") is True, "native candidates did not consume one backend-neutral plan")
    candidates = source_function.get("candidates", [])
    require({item.get("backend") for item in candidates} == {"cranelift", "llvm"}, "source-generated function did not execute through both AOT candidates")
    for candidate in candidates:
        require(int(candidate.get("object_bytes", 0)) > 0, f"{candidate.get('backend')} source-derived native object is empty")
        require(int(candidate.get("linked_shared_library_bytes", 0)) > 0, f"{candidate.get('backend')} source-derived native library is empty")
        cases = candidate.get("verified_case_results", [])
        require(bool(cases) and all(case.get("matches_interpreter") is True for case in cases), f"{candidate.get('backend')} source-derived results differ from the interpreter")
        native_benchmark = candidate.get("native_benchmark", {})
        interpreter_benchmark = candidate.get("interpreter_benchmark", {})
        require(int(candidate.get("helper_calls_in_native_function", -1)) == 0, f"{candidate.get('backend')} native scalar path unexpectedly calls Runtime helpers")
        require(int(candidate.get("native_managed_allocation_operations", -1)) == 0, f"{candidate.get('backend')} native scalar path unexpectedly allocates managed Runtime cells")
        require(int(native_benchmark.get("helper_calls", -1)) == 0, f"{candidate.get('backend')} native benchmark did not record helper-call count")
        require(native_benchmark.get("checksum") == interpreter_benchmark.get("checksum"), f"{candidate.get('backend')} native/interpreter benchmark checksums differ")

    dispatcher_fallback = any(
        item.get("function") == "ogm63_native_dispatch"
        and item.get("decision") == "portable_ogmb_interpreter"
        for item in report.get("source_compiler_fallbacks", [])
    )
    require(dispatcher_fallback, "unsupported source-generated native dispatcher did not select portable fallback")

    return {
        "source_path": expected_source["source"],
        "function": expected_source["function"],
        "production_frontend_and_compiler_used": True,
        "candidate_backends": sorted(item["backend"] for item in candidates),
        "all_verified_cases_match_interpreter": True,
        "unsupported_functions_use_portable_fallback": dispatcher_fallback,
    }


def resolve_artifact_path(raw_path: str, artifact_root: Path) -> Path:
    raw = Path(raw_path)
    candidates = [raw] if raw.is_absolute() else [artifact_root / raw, ROOT / raw]
    root = artifact_root.resolve()
    for candidate in candidates:
        resolved = candidate.resolve()
        try:
            resolved.relative_to(root)
        except ValueError:
            continue
        if resolved.is_file():
            return resolved
    raise VerificationError(
        f"native artifact is missing or outside the declared artifact directory: {raw_path}"
    )


def inventory_artifacts(artifact_root: Path, native_backends: dict[str, Any]) -> list[dict[str, Any]]:
    require(artifact_root.is_dir(), f"artifact directory does not exist: {artifact_root}")
    artifacts: list[dict[str, Any]] = []
    for path in sorted(item for item in artifact_root.rglob("*") if item.is_file()):
        artifacts.append({
            "path": path.relative_to(artifact_root).as_posix(),
            "bytes": path.stat().st_size,
            "sha256": sha256_file(path),
            "kind": path.suffix.lower().lstrip(".") or "file",
        })
    require(bool(artifacts), "native/portable proof artifact directory is empty")

    for backend, details in native_backends.items():
        object_info = details["native_object"]
        object_path = resolve_artifact_path(object_info["path"], artifact_root)
        require(object_path.read_bytes()[:4] == bytes.fromhex("7f454c46"), f"{backend} artifact is not an ELF object")
        require(object_path.stat().st_size == int(object_info["bytes"]), f"{backend} object size changed after report generation")
        require(any(item["path"] == object_path.relative_to(artifact_root).as_posix() for item in artifacts), f"{backend} object is absent from artifact inventory")
    return artifacts


def snapshot_inputs(destination: Path, manifest: dict[str, Any]) -> dict[str, Any]:
    destination.mkdir(parents=True, exist_ok=True)
    relative_paths = {
        "benchmarks/ogm71/manifest.json",
        "benchmarks/dual-backend/manifest.json",
        "benchmarks/backend-codegen/sources/ogm63-source-branch.js",
    }
    for item in manifest["canonical_core_ir_corpus"]:
        relative_paths.add(item["source"])
        relative_paths.add(item["core_ir"])
    for item in manifest["source_compiler_corpus"]:
        relative_paths.add(item["source"])

    files: list[dict[str, Any]] = []
    for relative in sorted(relative_paths):
        source = repository_file(relative)
        target = destination / relative
        target.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(source, target)
        files.append({
            "path": relative,
            "bytes": source.stat().st_size,
            "sha256": sha256_file(source),
        })

    index = {
        "schema": "ogma.ogm71-reproduction-inputs",
        "version": 1,
        "task": "OGM-71",
        "files": files,
        "reproduction_commands": [
            "python -m unittest discover -s benchmarks/dual-backend -p 'test_*.py' -v",
            "python benchmarks/dual-backend/run.py --iterations 1000 --output <report.json> --artifact-dir <artifacts>",
            "cargo run --manifest-path benchmarks/backend-codegen/Cargo.toml --locked --release --bin ogma-ogm63-core-ir-lowering -- <source-report.json>",
        ],
        "note": "These version-controlled fixtures are the deterministic minimized inputs for the current bounded proof. New divergences must be minimized and committed as additional fixtures.",
    }
    (destination / "reproduction-index.json").write_text(
        json.dumps(index, indent=2, sort_keys=True) + "\n", encoding="utf-8"
    )
    return {
        "directory": str(destination),
        "file_count": len(files),
        "files": files,
    }


def build_report(
    *,
    dual_report: dict[str, Any],
    native_build_report: dict[str, Any],
    source_report: dict[str, Any],
    artifact_root: Path,
    target_triple: str,
    manifest: dict[str, Any],
    reproduction: dict[str, Any],
) -> dict[str, Any]:
    validate_manifest(manifest, target_triple)
    source_revision = dual_report.get("source_revision")
    require(isinstance(source_revision, str) and bool(source_revision.strip()), "OGM-31 source revision is missing")
    require(dual_report.get("tested_revision") == source_revision, "OGM-31 report source and tested revisions differ")
    require(native_build_report.get("source_revision") == source_revision, "OGM-30 build report was generated from a different source revision")
    require(native_build_report.get("tested_revision") == source_revision, "OGM-30 build report tested a different source revision")
    require(source_report.get("repository_revision") == source_revision, "OGM-63 source-lowering report was generated from a different source revision")
    dual_summary = validate_dual_backend_report(dual_report, target_triple, manifest)
    build_summary = validate_native_build_report(native_build_report, target_triple, manifest)
    source_summary = validate_source_lowering_report(source_report, manifest, target_triple)
    artifacts = inventory_artifacts(artifact_root, dual_report["native_backends"])

    backend_report_keys = {"cranelift": "cranelift", "llvm": "llvm_backend"}
    for backend, report_key in backend_report_keys.items():
        native_build = native_build_report[report_key]
        build_object = resolve_artifact_path(native_build["native_object_path"], artifact_root)
        dual_object = resolve_artifact_path(
            dual_report["native_backends"][backend]["native_object"]["path"], artifact_root
        )
        require(build_object == dual_object, f"{backend} build and execution reports reference different native objects")
        require(
            build_object.stat().st_size == int(native_build["object_bytes"]),
            f"{backend} native build report object size does not match the emitted artifact",
        )
        require(
            build_object.stat().st_size == int(dual_report["native_backends"][backend]["native_object"]["bytes"]),
            f"{backend} differential report object size does not match the emitted artifact",
        )

    source_hashes = []
    for item in manifest["canonical_core_ir_corpus"]:
        source_path = repository_file(item["source"])
        core_ir_path = repository_file(item["core_ir"])
        source_hashes.append({
            "id": item["id"],
            "source": item["source"],
            "source_sha256": sha256_file(source_path),
            "core_ir": item["core_ir"],
            "core_ir_sha256": sha256_file(core_ir_path),
        })
    compiled_source = manifest["source_compiler_corpus"][0]
    compiled_source_path = repository_file(compiled_source["source"])

    backend_builds: dict[str, Any] = {}
    for item in manifest["candidate_backends"]:
        backend = item["id"]
        native = dual_report["native_backends"][backend]
        object_path = resolve_artifact_path(native["native_object"]["path"], artifact_root)
        backend_builds[backend] = {
            "backend": backend,
            "classification": item["classification"],
            "toolchain": item["toolchain"],
            "target_triple": target_triple,
            "optimization_profile": item["optimization_profile"],
            "object_artifact": {
                "path": object_path.relative_to(artifact_root).as_posix(),
                "format": native["native_object"]["format"],
                "bytes": object_path.stat().st_size,
                "sha256": sha256_file(object_path),
            },
            "compile_time_ns": native.get("compile"),
            "link_time_ns": native.get("link"),
            "runtime_helper_calls": native.get("runtime_helper_calls", {}),
            "workloads": native.get("workloads", []),
        }

    return {
        "schema": REPORT_SCHEMA,
        "version": 1,
        "task": "OGM-71",
        "status": "passed",
        "source_revision": dual_report.get("source_revision"),
        "tested_revision": native_build_report.get("tested_revision"),
        "target": {
            "triple": target_triple,
            "runner": manifest["proof_target"]["runner"],
            "classification": manifest["proof_target"]["classification"],
            "product_supported_targets": manifest["product_supported_targets"],
            "unlisted_target_status": manifest["target_policy"]["unlisted_target_status"],
            "target_policy_reason": manifest["target_policy"]["reason"],
        },
        "backend_decision": {
            "status": manifest["production_backend_decision"],
            "production_backend": None,
            "candidate_backends_are_experimental": True,
        },
        "semantic_equivalence": {
            "canonical_core_ir": dual_summary,
            "source_compiled": source_summary,
            "observations": {
                "portable_register": dual_report["differential_observations"]["portable_register"],
                "portable_stack": dual_report["differential_observations"]["portable_stack"],
                "cranelift": dual_report["differential_observations"]["cranelift"],
                "llvm": dual_report["differential_observations"]["llvm"],
                "all_equal": dual_report["differential_observations"]["all_equal"],
            },
        },
        "negative_coverage": manifest["negative_test_cases"],
        "build_reports": {
            "target_triple": target_triple,
            "optimization_goal": build_summary["optimization_goal"],
            "build_configuration": build_summary["build_configuration"],
            "toolchains": build_summary["toolchains"],
            "backends": backend_builds,
        },
        "artifacts": artifacts,
        "regression_inputs": {
            "canonical_core_ir": source_hashes,
            "source_compiled_fixture": {
                "path": compiled_source["source"],
                "function": compiled_source["function"],
                "sha256": sha256_file(compiled_source_path),
                "pipeline": compiled_source["pipeline"],
                "profile": compiled_source["profile"],
            },
            "reproduction_snapshot": reproduction,
        },
        "performance_and_lowering": {
            "helper_call_boundaries": {
                name: details["runtime_helper_calls"]
                for name, details in dual_report["native_backends"].items()
            },
            "source_native_interpreter_samples": {
                function["function"]: {
                    candidate["backend"]: {
                        "native": candidate["native_benchmark"],
                        "interpreter": candidate["interpreter_benchmark"],
                    }
                    for candidate in function.get("candidates", [])
                }
                for function in source_report.get("native_functions", [])
            },
        },
        "ci_policy": manifest["ci_policy"],
        "limitations": [
            "The OGM-31 JavaScript files are traceability references; the five fixtures entering that proof are canonical Core IR documents.",
            "The production frontend/compiler source-to-Core-IR path is currently proved for the bounded ogm63_source_branch numeric branch only.",
            "Cranelift and LLVM remain experimental candidates. OGM-62 NO-GO means there is no selected production AOT backend or declared product target.",
            "The x86_64 Linux CI host is proof-only. All unlisted target triples remain unsupported or unverified.",
            "The task-specific gate does not run full Test262, broad M4 differential hardening, promotion E2E or browser/runtime acceptance.",
            "The committed fixtures are deterministic reproduction inputs; no automatic delta-debugging engine is introduced by this task.",
        ],
    }


def main() -> int:
    parser = argparse.ArgumentParser(description="Validate the OGM-71 interpreter/AOT evidence gate.")
    parser.add_argument("--dual-backend-report", type=Path)
    parser.add_argument("--native-backend-report", type=Path)
    parser.add_argument("--source-lowering-report", type=Path)
    parser.add_argument("--target-triple")
    parser.add_argument("--artifact-dir", type=Path)
    parser.add_argument("--reproduction-dir", type=Path)
    parser.add_argument("--output", type=Path)
    parser.add_argument("--snapshot-only", action="store_true")
    args = parser.parse_args()

    manifest = load_json(MANIFEST_PATH)
    if args.snapshot_only:
        if args.reproduction_dir is None:
            parser.error("--snapshot-only requires --reproduction-dir")
        result = snapshot_inputs(args.reproduction_dir, manifest)
        print(json.dumps({"task": "OGM-71", "snapshot": result}, indent=2))
        return 0

    missing = [
        flag for flag, value in (
            ("--dual-backend-report", args.dual_backend_report),
            ("--native-backend-report", args.native_backend_report),
            ("--source-lowering-report", args.source_lowering_report),
            ("--target-triple", args.target_triple),
            ("--artifact-dir", args.artifact_dir),
            ("--reproduction-dir", args.reproduction_dir),
            ("--output", args.output),
        ) if value is None
    ]
    if missing:
        parser.error("missing required arguments: " + ", ".join(missing))

    args.output.parent.mkdir(parents=True, exist_ok=True)
    try:
        reproduction = snapshot_inputs(args.reproduction_dir, manifest)
        report = build_report(
            dual_report=load_json(args.dual_backend_report),
            native_build_report=load_json(args.native_backend_report),
            source_report=load_json(args.source_lowering_report),
            artifact_root=args.artifact_dir,
            target_triple=args.target_triple,
            manifest=manifest,
            reproduction=reproduction,
        )
        args.output.write_text(
            json.dumps(report, indent=2, sort_keys=True, ensure_ascii=False) + "\n",
            encoding="utf-8",
        )
        print(json.dumps({
            "task": report["task"],
            "status": report["status"],
            "target": report["target"]["triple"],
            "backends": sorted(report["build_reports"]["backends"]),
            "canonical_core_ir_fixtures": report["semantic_equivalence"]["canonical_core_ir"]["fixture_count"],
            "source_compiled_function": report["regression_inputs"]["source_compiled_fixture"]["function"],
            "artifacts": len(report["artifacts"]),
            "report": str(args.output),
        }, indent=2))
        return 0
    except Exception as error:
        failure = {
            "schema": REPORT_SCHEMA,
            "version": 1,
            "task": "OGM-71",
            "status": "failed",
            "target": args.target_triple,
            "error_type": type(error).__name__,
            "error": str(error),
            "inputs": {
                "dual_backend_report": str(args.dual_backend_report),
                "native_backend_report": str(args.native_backend_report),
                "source_lowering_report": str(args.source_lowering_report),
                "artifact_dir": str(args.artifact_dir),
                "reproduction_dir": str(args.reproduction_dir),
            },
        }
        args.output.write_text(
            json.dumps(failure, indent=2, sort_keys=True, ensure_ascii=False) + "\n",
            encoding="utf-8",
        )
        raise


if __name__ == "__main__":
    raise SystemExit(main())
