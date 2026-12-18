from __future__ import annotations

import copy
import json
import tempfile
import unittest
from pathlib import Path

import verify


class OGM71ManifestTests(unittest.TestCase):
    def setUp(self) -> None:
        self.manifest = verify.load_json(verify.MANIFEST_PATH)

    def test_manifest_keeps_production_backend_and_product_targets_unselected(self) -> None:
        verify.validate_manifest(self.manifest, "x86_64-unknown-linux-gnu")
        self.assertIsNone(self.manifest["production_backend"])
        self.assertEqual([], self.manifest["product_supported_targets"])

    def test_manifest_rejects_a_product_target_without_new_backend_decision(self) -> None:
        manifest = copy.deepcopy(self.manifest)
        manifest["product_supported_targets"] = ["x86_64-unknown-linux-gnu"]
        with self.assertRaisesRegex(verify.VerificationError, "product target matrix"):
            verify.validate_manifest(manifest, "x86_64-unknown-linux-gnu")

    def test_manifest_rejects_a_target_other_than_the_proof_target(self) -> None:
        with self.assertRaisesRegex(verify.VerificationError, "not the declared proof target"):
            verify.validate_manifest(self.manifest, "aarch64-unknown-linux-gnu")

    def test_manifest_rejects_promoting_an_experimental_candidate(self) -> None:
        manifest = copy.deepcopy(self.manifest)
        manifest["candidate_backends"][0]["classification"] = "production"
        with self.assertRaisesRegex(verify.VerificationError, "must remain an experimental candidate"):
            verify.validate_manifest(manifest, "x86_64-unknown-linux-gnu")

    def test_manifest_requires_the_executable_ogm31_corpus(self) -> None:
        manifest = copy.deepcopy(self.manifest)
        manifest["canonical_core_ir_corpus"][0]["core_ir"] = "tests/core-ir/fixtures/another-fixture.json"
        with self.assertRaisesRegex(verify.VerificationError, "corpus differs from the executable OGM-31 manifest"):
            verify.validate_manifest(manifest, "x86_64-unknown-linux-gnu")


class OGM71EvidenceTests(unittest.TestCase):
    def setUp(self) -> None:
        self.observations = {
            "branch_equal": {"return": 7.0, "host_trace": []},
            "host_call": {"return": 42.0, "host_trace": ["benchmark.host.echo"]},
        }

    def make_dual_report(self) -> dict:
        native = {}
        for backend in ("cranelift", "llvm"):
            native[backend] = {
                "semantic_observations": copy.deepcopy(self.observations),
                "native_object": {
                    "path": f"native/{backend}.o",
                    "format": "ELF relocatable object (.o)",
                    "bytes": 32,
                },
                "runtime_integration": {
                    "ogm19_abi_v1_negotiated": True,
                    "ogm32_aot_host_calls": {"aot_abi_v1_validated": True},
                },
                "runtime_helper_calls": {"Heap::js_add": 5},
                "compile": 100,
                "link": 200,
                "workloads": [],
            }
        return {
            "task": "OGM-31",
            "target": "x86_64-unknown-linux-gnu",
            "source_revision": "abc123",
            "tested_revision": "abc123",
            "differential_observations": {
                "all_equal": True,
                "portable_register": copy.deepcopy(self.observations),
                "portable_stack": copy.deepcopy(self.observations),
                "cranelift": copy.deepcopy(self.observations),
                "llvm": copy.deepcopy(self.observations),
            },
            "portable_bytecode": {"stack_register_observations_equal": True},
            "source_fixtures": [
                {
                    "id": item["id"],
                    "source": item["source"],
                    "core_ir": item["core_ir"],
                    "source_sha256": verify.sha256_file(verify.repository_file(item["source"])),
                    "core_ir_sha256": verify.sha256_file(verify.repository_file(item["core_ir"])),
                }
                for item in verify.load_json(verify.MANIFEST_PATH)["canonical_core_ir_corpus"]
            ],
            "native_backends": native,
            "acceptance": {"differential": True, "fallback": True},
            "unsupported_aot_fallback": {
                "aot_outcome": "unsupported",
                "unsupported_operations": ["js.get_property", "js.set_property"],
                "selected_fallback": "portable-register-bytecode-interpreter",
                "expected": {"value": 17, "host_trace": ["read", "write"]},
                "observed": {"value": 17, "host_trace": ["read", "write"]},
                "stack_register_equivalence": True,
            },
            "negative_cases": {
                "tampered_ogmb": {"rejected": True},
                "unsupported_aot_operations_fail_closed": {
                    "verified": True,
                    "fallback_selected": "portable-register-bytecode-interpreter",
                },
            },
        }

    def make_native_build_report(self) -> dict:
        return {
            "task": "OGM-30",
            "source_revision": "abc123",
            "tested_revision": "abc123",
            "native_target_triple": "x86_64-unknown-linux-gnu",
            "optimization_goal": "throughput",
            "build_configuration": "release; throughput goal; Cranelift opt_level=speed; LLVM OptimizationLevel::Default; host CPU/features matched; PIC",
            "rustc": "rustc 1.100.0",
            "llvm": "LLVM 18.1.8",
            "llvm_target_cpu": "native",
            "llvm_target_features": "host-matched",
            "clang": "clang 18.1.8",
            "host_arch": "x86_64",
            "os": "Linux 6.8",
            "cranelift": {
                "native_object_path": "native/cranelift.o",
                "object_bytes": 1,
                "shared_library_bytes": 2,
            },
            "llvm_backend": {
                "native_object_path": "native/llvm.o",
                "object_bytes": 1,
                "shared_library_bytes": 2,
            },
        }

    def make_source_report(self) -> dict:
        candidates = []
        for backend in ("cranelift", "llvm"):
            candidates.append({
                "backend": backend,
                "object_bytes": 64,
                "linked_shared_library_bytes": 96,
                "verified_case_results": [{"matches_interpreter": True}],
                "helper_calls_in_native_function": 0,
                "native_managed_allocation_operations": 0,
                "native_benchmark": {
                    "helper_calls": 0,
                    "checksum": 123,
                },
                "interpreter_benchmark": {"checksum": 123},
            })
        return {
            "task": "OGM-63",
            "repository_revision": "abc123",
            "target": {"architecture": "x86_64", "operating_system": "linux", "rust_host_triple": "x86_64-unknown-linux-gnu"},
            "decision": {
                "production_backend": None,
                "production_codegen_crate_added": False,
                "portable_ogmb_interpreter_remains_semantic_oracle": True,
            },
            "native_functions": [{
                "function": "ogm63_source_branch",
                "same_backend_neutral_plan_used_by_both_candidates": True,
                "candidates": candidates,
            }],
            "source_compiler_fallbacks": [{
                "function": "ogm63_native_dispatch",
                "decision": "portable_ogmb_interpreter",
            }],
        }

    def test_dual_backend_rejects_any_candidate_observation_divergence(self) -> None:
        report = self.make_dual_report()
        report["differential_observations"]["llvm"]["host_call"]["return"] = 0
        report["native_backends"]["llvm"]["semantic_observations"]["host_call"]["return"] = 0
        with self.assertRaisesRegex(verify.VerificationError, "differential observations differ from the portable interpreter"):
            verify.validate_dual_backend_report(
                report, "x86_64-unknown-linux-gnu", verify.load_json(verify.MANIFEST_PATH)
            )

    def test_dual_backend_rejects_inconsistent_duplicate_native_observations(self) -> None:
        report = self.make_dual_report()
        report["native_backends"]["llvm"]["semantic_observations"]["host_call"]["return"] = 0
        with self.assertRaisesRegex(verify.VerificationError, "backend report and top-level observations disagree"):
            verify.validate_dual_backend_report(
                report, "x86_64-unknown-linux-gnu", verify.load_json(verify.MANIFEST_PATH)
            )

    def test_dual_backend_requires_negative_bytecode_and_fallback_coverage(self) -> None:
        report = self.make_dual_report()
        report["negative_cases"]["tampered_ogmb"]["rejected"] = False
        with self.assertRaisesRegex(verify.VerificationError, "tampered portable bytecode"):
            verify.validate_dual_backend_report(
                report, "x86_64-unknown-linux-gnu", verify.load_json(verify.MANIFEST_PATH)
            )

    def test_native_build_report_rejects_target_mismatch(self) -> None:
        report = self.make_native_build_report()
        report["native_target_triple"] = "aarch64-unknown-linux-gnu"
        with self.assertRaisesRegex(verify.VerificationError, "does not match the proof target"):
            verify.validate_native_build_report(
                report, "x86_64-unknown-linux-gnu", verify.load_json(verify.MANIFEST_PATH)
            )

    def test_source_lowering_requires_both_candidate_results_to_match(self) -> None:
        report = self.make_source_report()
        report["native_functions"][0]["candidates"][1]["verified_case_results"][0]["matches_interpreter"] = False
        with self.assertRaisesRegex(verify.VerificationError, "source-derived results differ"):
            verify.validate_source_lowering_report(report, verify.load_json(verify.MANIFEST_PATH), "x86_64-unknown-linux-gnu")

    def test_source_lowering_rejects_host_triple_mismatch(self) -> None:
        report = self.make_source_report()
        report["target"]["rust_host_triple"] = "aarch64-unknown-linux-gnu"
        with self.assertRaisesRegex(verify.VerificationError, "target triple"):
            verify.validate_source_lowering_report(
                report, verify.load_json(verify.MANIFEST_PATH), "x86_64-unknown-linux-gnu"
            )

    def test_source_lowering_requires_unsupported_function_fallback(self) -> None:
        report = self.make_source_report()
        report["source_compiler_fallbacks"] = []
        with self.assertRaisesRegex(verify.VerificationError, "dispatcher"):
            verify.validate_source_lowering_report(report, verify.load_json(verify.MANIFEST_PATH), "x86_64-unknown-linux-gnu")

    def test_reproduction_snapshot_hashes_and_copies_canonical_inputs(self) -> None:
        manifest = verify.load_json(verify.MANIFEST_PATH)
        with tempfile.TemporaryDirectory() as directory:
            snapshot = verify.snapshot_inputs(Path(directory) / "inputs", manifest)
            self.assertGreaterEqual(snapshot["file_count"], 13)
            index = json.loads(
                (Path(directory) / "inputs" / "reproduction-index.json").read_text(encoding="utf-8")
            )
            for item in index["files"]:
                copied = Path(directory) / "inputs" / item["path"]
                self.assertTrue(copied.is_file(), item["path"])
                self.assertEqual(item["sha256"], verify.sha256_file(copied))

    def test_full_report_composes_backend_proofs_and_hashed_artifacts(self) -> None:
        manifest = verify.load_json(verify.MANIFEST_PATH)
        dual = self.make_dual_report()
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            artifacts = root / "artifacts"
            native_dir = artifacts / "native"
            native_dir.mkdir(parents=True)
            native_build = self.make_native_build_report()
            for backend in ("cranelift", "llvm"):
                object_path = native_dir / f"{backend}.o"
                object_bytes = b"\x7fELF" + backend.encode("ascii")
                object_path.write_bytes(object_bytes)
                dual["native_backends"][backend]["native_object"]["path"] = str(object_path)
                dual["native_backends"][backend]["native_object"]["bytes"] = len(object_bytes)
                build_key = "cranelift" if backend == "cranelift" else "llvm_backend"
                native_build[build_key]["native_object_path"] = str(object_path)
                native_build[build_key]["object_bytes"] = len(object_bytes)

            reproduction = verify.snapshot_inputs(root / "reproduction", manifest)
            report = verify.build_report(
                dual_report=dual,
                native_build_report=native_build,
                source_report=self.make_source_report(),
                artifact_root=artifacts,
                target_triple="x86_64-unknown-linux-gnu",
                manifest=manifest,
                reproduction=reproduction,
            )

            self.assertEqual("passed", report["status"])
            self.assertEqual("NO_GO", report["backend_decision"]["status"])
            self.assertEqual([], report["target"]["product_supported_targets"])
            self.assertEqual(
                ["cranelift", "llvm"],
                sorted(report["build_reports"]["backends"]),
            )
            self.assertEqual(2, len(report["artifacts"]))
            self.assertTrue(all(len(item["sha256"]) == 64 for item in report["artifacts"]))
            self.assertTrue(report["semantic_equivalence"]["observations"]["all_equal"])

            native_build["llvm_backend"]["object_bytes"] += 1
            with self.assertRaisesRegex(verify.VerificationError, "build report object size"):
                verify.build_report(
                    dual_report=dual,
                    native_build_report=native_build,
                    source_report=self.make_source_report(),
                    artifact_root=artifacts,
                    target_triple="x86_64-unknown-linux-gnu",
                    manifest=manifest,
                    reproduction=reproduction,
                )

    def test_full_report_rejects_mixed_source_revisions(self) -> None:
        manifest = verify.load_json(verify.MANIFEST_PATH)
        dual = self.make_dual_report()
        native_build = self.make_native_build_report()
        source = self.make_source_report()
        native_build["tested_revision"] = "different-commit"
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            with self.assertRaisesRegex(verify.VerificationError, "tested a different source revision"):
                verify.build_report(
                    dual_report=dual,
                    native_build_report=native_build,
                    source_report=source,
                    artifact_root=root / "missing-artifacts",
                    target_triple="x86_64-unknown-linux-gnu",
                    manifest=manifest,
                    reproduction={},
                )

    def test_full_report_rejects_a_source_report_from_another_revision(self) -> None:
        manifest = verify.load_json(verify.MANIFEST_PATH)
        dual = self.make_dual_report()
        native_build = self.make_native_build_report()
        source = self.make_source_report()
        source["repository_revision"] = "different-commit"
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            with self.assertRaisesRegex(verify.VerificationError, "OGM-63 source-lowering report"):
                verify.build_report(
                    dual_report=dual,
                    native_build_report=native_build,
                    source_report=source,
                    artifact_root=root / "missing-artifacts",
                    target_triple="x86_64-unknown-linux-gnu",
                    manifest=manifest,
                    reproduction={},
                )

    def test_native_artifact_path_cannot_escape_the_ci_artifact_directory(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            artifact_root = root / "artifacts"
            artifact_root.mkdir()
            outside = root / "outside.o"
            outside.write_bytes(b"\x7fELFexternal")
            with self.assertRaisesRegex(verify.VerificationError, "outside the declared artifact directory"):
                verify.resolve_artifact_path(str(outside), artifact_root)


if __name__ == "__main__":
    unittest.main()
