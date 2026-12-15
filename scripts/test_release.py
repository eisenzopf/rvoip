#!/usr/bin/env python3
"""Tests for the unified workspace release implementation."""

from __future__ import annotations

import contextlib
import importlib.util
import io
import json
from pathlib import Path
import stat
import subprocess
import tempfile
import tomllib
import unittest
from unittest import mock


SCRIPT = Path(__file__).with_name("release.py")
SPEC = importlib.util.spec_from_file_location("rvoip_release", SCRIPT)
assert SPEC and SPEC.loader
release = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(release)


def package(name: str, version: str, dependencies: list[dict] | None = None) -> dict:
    return {
        "name": name,
        "version": version,
        "dependencies": dependencies or [],
        "manifest_path": f"/tmp/{name}/Cargo.toml",
        "id": name,
        "publish": None,
    }


def dependency(name: str, kind: str | None = None) -> dict:
    return {"name": name, "kind": kind}


def targeted_attestation_fixture(
    root: Path,
) -> tuple[Path, str, str, dict[str, object]]:
    release.run(["git", "init", "-b", "main"], cwd=root)
    release.run(["git", "config", "user.name", "Release Test"], cwd=root)
    release.run(
        ["git", "config", "user.email", "release-test@example.invalid"],
        cwd=root,
    )
    changed = root / "docs/PRD.md"
    changed.parent.mkdir(parents=True)
    changed.write_text("base\n")
    changed_path = changed.relative_to(root).as_posix()
    release.run(["git", "add", changed_path], cwd=root)
    release.run(["git", "commit", "-m", "base"], cwd=root)
    base = release.git_output(root, "rev-parse", "HEAD")
    release.run(["git", "tag", release.TARGETED_DELTA_BASE_TAG, base], cwd=root)
    changed.write_text("release\n")
    release.run(["git", "add", changed_path], cwd=root)
    release.run(["git", "commit", "-m", "release"], cwd=root)
    head = release.git_output(root, "rev-parse", "HEAD")

    postgres_evidence = root / "postgres-live.json"
    postgres_payload = {
        "schema": release.TARGETED_POSTGRES_EVIDENCE_SCHEMA,
        "git_commit": head,
        "argv": list(release.TARGETED_POSTGRES_COMMAND),
        "exit_status": 0,
        "live_database": True,
        "ephemeral_database": True,
        "server_version": "PostgreSQL 17.2",
        "environment": {
            "provider": "temporary-test-service",
            "image": "postgres:17.2",
            "database": "rvoip_vcon_test",
            "run_id": "release-test-001",
        },
        "recorded_at": "2026-07-29T00:00:00Z",
    }
    postgres_evidence.write_text(json.dumps(postgres_payload))
    payload: dict[str, object] = {
        "schema": release.TARGETED_DELTA_ATTESTATION_SCHEMA,
        "release": {
            "version": "0.3.3",
            "git_commit": head,
            "base_commit": base,
            "vcon_schema_commit": release.VCON_SCHEMA_COMMIT,
        },
        "allowed_changed_paths": [changed_path],
        "commands": [
            {
                "name": name,
                "argv": list(argv),
                "exit_status": 0,
                "git_commit": head,
            }
            for name, argv in release.TARGETED_DELTA_COMMANDS
        ],
        "postgresql": {
            "live_database": True,
            "ephemeral_database": True,
            "server_version": "PostgreSQL 17.2",
            "environment": {
                "provider": "temporary-test-service",
                "image": "postgres:17.2",
                "database": "rvoip_vcon_test",
                "run_id": "release-test-001",
            },
            "command": {
                "name": "postgres-core-store-live",
                "argv": list(release.TARGETED_POSTGRES_COMMAND),
                "exit_status": 0,
                "git_commit": head,
            },
            "evidence": {
                "path": postgres_evidence.name,
                "sha256": release.hashlib.sha256(
                    postgres_evidence.read_bytes()
                ).hexdigest(),
            },
        },
        "approval": {
            "approved_by": "project-owner",
            "approved_at": "2026-07-29T00:00:00Z",
            "rationale": "The release delta is limited to the approved vCon fixes.",
        },
    }
    attestation = root / "targeted-delta.json"
    attestation.write_text(json.dumps(payload))
    return attestation, base, head, payload


class ReleaseTests(unittest.TestCase):
    def test_semver_requires_stable_three_part_version(self) -> None:
        self.assertEqual(release.require_version("0.3.0"), "0.3.0")
        for value in ("0.3", "v0.3.0", "0.3.0-beta.1", "next"):
            with self.subTest(value=value), self.assertRaises(release.ReleaseError):
                release.require_version(value)

    def test_release_lockfiles_cover_root_and_standalone_examples(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "examples").mkdir()
            (root / "Cargo.toml").write_text("[workspace]\n")
            (root / "examples/Cargo.toml").write_text("[workspace]\n")
            commands: list[list[str]] = []

            def fake_run(
                argv: list[str],
                *,
                cwd: Path,
                **_: object,
            ) -> subprocess.CompletedProcess[str]:
                self.assertEqual(cwd, root)
                commands.append(argv)
                return subprocess.CompletedProcess(argv, 0, "{}", "")

            with mock.patch.object(release, "run", side_effect=fake_run):
                release.refresh_release_lockfiles(root)
                release.validate_release_lockfiles(root)

            self.assertEqual(
                release.release_lock_paths(root),
                (root / "Cargo.lock", root / "examples/Cargo.lock"),
            )
            self.assertEqual(
                commands,
                [
                    [
                        "cargo",
                        "metadata",
                        "--manifest-path",
                        "Cargo.toml",
                        "--format-version",
                        "1",
                    ],
                    [
                        "cargo",
                        "metadata",
                        "--manifest-path",
                        "examples/Cargo.toml",
                        "--format-version",
                        "1",
                    ],
                    [
                        "cargo",
                        "metadata",
                        "--manifest-path",
                        "Cargo.toml",
                        "--format-version",
                        "1",
                        "--locked",
                    ],
                    [
                        "cargo",
                        "metadata",
                        "--manifest-path",
                        "examples/Cargo.toml",
                        "--format-version",
                        "1",
                        "--locked",
                    ],
                ],
            )

    def test_topological_order_includes_0_3_and_ignores_dev_cycle(self) -> None:
        packages = {
            "core": package(
                "core", "0.3.0", [dependency("facade", "dev")]
            ),
            "transport": package(
                "transport", "0.3.0", [dependency("core")]
            ),
            "facade": package(
                "facade", "0.3.0", [dependency("transport")]
            ),
        }
        self.assertEqual(
            release.topological_order(packages),
            ["core", "transport", "facade"],
        )

    def test_normal_dependency_cycle_fails_closed(self) -> None:
        packages = {
            "a": package("a", "0.3.0", [dependency("b")]),
            "b": package("b", "0.3.0", [dependency("a")]),
        }
        with self.assertRaises(release.ReleaseError):
            release.topological_order(packages)

    def test_versioned_dev_dependency_cycle_fails_before_publish(self) -> None:
        packages = {
            "core": package(
                "core", "0.3.0",
                [{"name": "harness", "kind": "dev", "req": "^0.3.0"}],
            ),
            "harness": package("harness", "0.3.0", [dependency("core")]),
        }
        with self.assertRaisesRegex(
            release.ReleaseError, "publishable workspace dependency cycle"
        ):
            release.topological_order(packages)

    def test_workspace_package_discovery_rejects_duplicates(self) -> None:
        metadata = {
            "workspace_members": ["first", "second"],
            "packages": [
                {**package("same", "0.3.0"), "id": "first"},
                {**package("same", "0.3.0"), "id": "second"},
            ],
        }
        with self.assertRaises(release.ReleaseError):
            release.publishable_packages(metadata)

    def test_manifest_version_migration_is_section_scoped(self) -> None:
        source = """[package]
name = "demo"
version = "0.1.3"

[dependencies]
other = { version = "7.5" }
"""
        expected = """[package]
name = "demo"
version.workspace = true

[dependencies]
other = { version = "7.5" }
"""
        self.assertEqual(
            release.replace_section_version(
                source, "package", "version.workspace = true"
            ),
            expected,
        )

    def test_workspace_dependency_update_only_changes_internal_entries(self) -> None:
        source = """[workspace.dependencies]
rvoip-a = { path = "a", version = "0.1.3" }
serde = { version = "1.0" }
"""
        updated = release.update_workspace_dependency_versions(
            source, {"rvoip-a"}, "0.3.0"
        )
        self.assertIn('rvoip-a = { path = "a", version = "0.3.0" }', updated)
        self.assertIn('serde = { version = "1.0" }', updated)

    def test_workspace_dependency_update_resolves_renamed_package(self) -> None:
        source = """[workspace.dependencies]
rtc = { package = "rvoip-rtc", path = "rtc", version = "0.3.3" }
serde = { version = "1.0" }
"""
        updated = release.update_workspace_dependency_versions(
            source, {"rvoip-rtc"}, "0.3.4"
        )
        self.assertIn(
            'rtc = { package = "rvoip-rtc", path = "rtc", version = "0.3.4" }',
            updated,
        )
        self.assertIn('serde = { version = "1.0" }', updated)

    def test_planned_version_edits_update_renamed_member_dependency(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            rtc_manifest = root / "rvoip-rtc/Cargo.toml"
            stack_manifest = root / "rvoip-webrtc-stack/Cargo.toml"
            rtc_manifest.parent.mkdir()
            stack_manifest.parent.mkdir()
            (root / "Cargo.toml").write_text(
                """[workspace.package]
version = "0.3.3"

[workspace.dependencies]
rvoip-rtc = { path = "rvoip-rtc", version = "0.3.3" }
rvoip-webrtc-stack = { path = "rvoip-webrtc-stack", version = "0.3.3" }
"""
            )
            rtc_manifest.write_text(
                """[package]
name = "rvoip-rtc"
version.workspace = true
"""
            )
            stack_manifest.write_text(
                """[package]
name = "rvoip-webrtc-stack"
version.workspace = true

[dependencies.rtc]
version = "0.3.3"
path = "../rvoip-rtc"
package = "rvoip-rtc"

[dependencies.serde_json]
version = "1.0"

[dev-dependencies]
rvoip-rtc = { path = "../rvoip-rtc" }
"""
            )
            packages = {
                "rvoip-rtc": {
                    **package("rvoip-rtc", "0.3.3"),
                    "manifest_path": str(rtc_manifest),
                },
                "rvoip-webrtc-stack": {
                    **package(
                        "rvoip-webrtc-stack",
                        "0.3.3",
                        [
                            {
                                "name": "rvoip-rtc",
                                "rename": "rtc",
                                "req": "^0.3.3",
                                "kind": None,
                            },
                            {
                                "name": "rvoip-rtc",
                                "rename": None,
                                "req": "*",
                                "kind": "dev",
                            },
                        ],
                    ),
                    "manifest_path": str(stack_manifest),
                },
            }

            edits = release.planned_version_edits(root, packages, "0.3.4")

            self.assertIn(
                'rvoip-rtc = { path = "rvoip-rtc", version = "0.3.4" }',
                edits[root / "Cargo.toml"].decode(),
            )
            self.assertIn(
                '[dependencies.rtc]\nversion = "0.3.4"',
                edits[stack_manifest].decode(),
            )
            self.assertIn(
                '[dependencies.serde_json]\nversion = "1.0"',
                edits[stack_manifest].decode(),
            )
            self.assertIn(
                'rvoip-rtc = { path = "../rvoip-rtc" }',
                edits[stack_manifest].decode(),
            )

    def test_planned_release_metadata_edits_update_all_active_markers(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            active_files = {
                Path("README.md"): (
                    "> **Unified `0.3.5` release train.**\n"
                    'rvoip-sip = "0.3.5"\n'
                ),
                Path("crates/sip/rvoip-sip/docs/BETA_RELEASE_CHECKLIST.md"): (
                    "Current candidate and runtime crate version: `0.3.5`.\n"
                ),
                Path("docs/release/RELEASE_NOTES_NEXT.md"): (
                    "# rvoip 0.3.5 Release Candidate Notes\n"
                ),
            }
            for relative_path, body in active_files.items():
                path = root / relative_path
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(body, encoding="utf-8")

            with mock.patch.object(
                release, "ACTIVE_RELEASE_METADATA_FILES", tuple(active_files)
            ):
                edits = release.planned_release_metadata_edits(
                    root, "0.3.5", "0.3.6"
                )

            self.assertEqual(set(edits), {root / path for path in active_files})
            for payload in edits.values():
                self.assertIn("0.3.6", payload.decode())
                self.assertNotIn("0.3.5", payload.decode())

    def test_write_atomic_preserves_existing_executable_mode(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "release-helper.sh"
            path.write_bytes(b"#!/bin/sh\nexit 1\n")
            path.chmod(0o755)

            release.write_atomic(path, b"#!/bin/sh\nexit 0\n")

            self.assertEqual(path.read_bytes(), b"#!/bin/sh\nexit 0\n")
            self.assertEqual(stat.S_IMODE(path.stat().st_mode), 0o755)

    def test_planned_release_metadata_edits_fail_closed_on_missing_marker(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "README.md").write_text("no active marker\n", encoding="utf-8")
            with mock.patch.object(
                release, "ACTIVE_RELEASE_METADATA_FILES", (Path("README.md"),)
            ):
                with self.assertRaisesRegex(
                    release.ReleaseError, "does not reference workspace version"
                ):
                    release.planned_release_metadata_edits(
                        root, "0.3.5", "0.3.6"
                    )

    def test_candidate_aware_metadata_preserves_historical_versions(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            path = root / "README.md"
            path.write_text(
                "# 0.3.10 candidate\n"
                "Current workspace runtime crate version: `0.3.9`.\n"
                "Current qualified runtime crate version: `0.3.9`.\n"
                "0.3.9 remains the latest published release.\n"
                'rvoip = { version = "0.3.9", features = ["sip"] }\n',
                encoding="utf-8",
            )
            with mock.patch.object(
                release, "ACTIVE_RELEASE_METADATA_FILES", (Path("README.md"),)
            ):
                edits = release.planned_release_metadata_edits(
                    root, "0.3.9", "0.3.10"
                )

            updated = edits[path].decode()
            self.assertIn(
                "Current workspace runtime crate version: `0.3.10`", updated
            )
            self.assertIn(
                "Current qualified runtime crate version: `0.3.9`", updated
            )
            self.assertIn("0.3.9 remains the latest published release", updated)
            self.assertIn('rvoip = { version = "0.3.10"', updated)

    # The 0.5.0 bump's Prepare relabelled these 0.4.0 evidence and history
    # lines as 0.5.0 (restored by hand in 2ae9fa49c), and correctly bumped
    # the live references below them.
    RELEASE_EVIDENCE_LINES_0_4_0 = (
        "retains prior releases and the detailed 0.4.0 performance evaluation.",
        "## Current 0.4.0 release evidence",
        "[`v0.4.0`](https://github.com/eisenzopf/rvoip/releases/tag/v0.4.0) and",
        "Current published qualified runtime crate version: `0.4.0`.",
        "Protected run `38195041080` qualified the exact published `0.4.0` commit",
        "`f4d528eaabbac935bce9a6404d3ce4fdec35ed0f` (tag `v0.4.0`, publish run",
        "| RFC 4028 session timers | Yes after 0.4.0: `session_timer` on dedicated `timers = yes` endpoints |",
        "After 0.4.0 the FreeSWITCH gate also runs `rtcp_mux` and `session_timer`",
        "`examples/pbx/pbx_evidence.sh`. These rows are release-gated after 0.4.0; no",
        "matrix and becomes mandatory in 0.4.0.",
        "Current published reference: [protected 0.4.0 qualification](BETA_RELEASE_REPORT.md),",
        "(tag `v0.4.0`). Its performance rows ran fresh on 16-vCPU AWS `m5.4xlarge`",
        "The deployment profile constructors added in `0.4.0` (`Config::public_server`,",
        "The published `0.4.0` release came from a strict, exact-source qualification.",
        "`0.4.0` is also the first release gated on the RFC 7501/7502 benchmark",
    )
    LIVE_RELEASE_LINES_0_4_0 = (
        "[![rvoip](https://img.shields.io/crates/v/rvoip.svg?label=rvoip&release=0.4.0)](https://crates.io/crates/rvoip/0.4.0)",
        "[![SIP API](https://img.shields.io/docsrs/rvoip-sip/0.4.0?label=SIP%20API)](https://docs.rs/rvoip-sip/0.4.0/rvoip_sip/)",
        'rvoip = { version = "0.4.0", features = ["app"] }',
        "All 14 extension crates ship at `0.4.0`. They stay optional so protocol",
        "> **Unified `0.4.0` release train.** The `sip` feature is the release-gated beta",
        "> **rvoip 0.4.0 security notice:** direct AES-CM SRTP and SDES remain",
        "as available below may be selected in 0.4.0.",
        "## SRTP availability in 0.4.0",
        "| Kamailio | Transaction-stateful proxy interoperability peer | Required for the `0.4.0` proxy release gate. |",
        "Jambonz 0.4.0 profile's UDP/plain-RTP boundary: authenticated registration,",
        "| Scenario | Required for `0.4.0` |",
        "publication of `0.4.0` requires a new complete matrix PASS.",
        "feature-gated 0.4.0 capability whose claim is bounded by fresh protected",
        "- **[API reference](https://docs.rs/rvoip-sip-core/0.4.0/rvoip_sip_core/)** - Published types and methods for this release",
        "crate now carries the required 0.4.0 package version.",
        'EXPECTED_RELEASE_VERSION="0.4.0"',
    )

    def test_release_evidence_lines_match_the_0_5_0_bump(self) -> None:
        for line in self.RELEASE_EVIDENCE_LINES_0_4_0:
            with self.subTest(evidence=line):
                self.assertTrue(release.release_evidence_line(line, "0.4.0"))
        for line in self.LIVE_RELEASE_LINES_0_4_0:
            with self.subTest(live=line):
                self.assertFalse(release.release_evidence_line(line, "0.4.0"))

    def test_all_marker_update_keeps_release_evidence_lines(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            path = root / "README.md"
            body = "\n".join(
                self.RELEASE_EVIDENCE_LINES_0_4_0 + self.LIVE_RELEASE_LINES_0_4_0
            ) + "\n"
            path.write_text(body, encoding="utf-8")
            with mock.patch.object(
                release, "ACTIVE_RELEASE_METADATA_FILES", (Path("README.md"),)
            ):
                edits = release.planned_release_metadata_edits(
                    root, "0.4.0", "0.5.0"
                )

            updated = edits[path].decode().splitlines()
            evidence = len(self.RELEASE_EVIDENCE_LINES_0_4_0)
            self.assertEqual(updated[:evidence], list(self.RELEASE_EVIDENCE_LINES_0_4_0))
            self.assertEqual(
                updated[evidence:],
                [line.replace("0.4.0", "0.5.0") for line in self.LIVE_RELEASE_LINES_0_4_0],
            )
            self.assertTrue(edits[path].decode().endswith("\n"))

    def test_active_release_metadata_rejects_stale_dependency_example(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "README.md").write_text(
                "Current version 0.3.9\n"
                'rvoip = { version = "0.3.8", features = ["sip"] }\n',
                encoding="utf-8",
            )
            with mock.patch.object(
                release, "ACTIVE_RELEASE_METADATA_FILES", (Path("README.md"),)
            ):
                with self.assertRaisesRegex(
                    release.ReleaseError, "stale rvoip dependency example"
                ):
                    release.validate_active_release_metadata(root, "0.3.9")

    def test_live_dependency_scan_covers_documentation_and_doc_comments(
        self,
    ) -> None:
        stale_snippets = {
            Path("crates/a/README.md"): 'rvoip-a = { version = "0.3.10" }\n',
            Path("crates/b/src/lib.rs"): '//! rvoip-b = "0.3.11"\n',
            Path("crates/c/README.md"): 'rvoip-c = { version = "0.3", features = [] }\n',
            Path("docs/GUIDE.md"): (
                'codec = { package = "rvoip-codec-core", version = "0.3.9" }\n'
            ),
        }
        for relative_path, body in stale_snippets.items():
            with self.subTest(path=str(relative_path)):
                with tempfile.TemporaryDirectory() as directory:
                    root = Path(directory)
                    path = root / relative_path
                    path.parent.mkdir(parents=True)
                    path.write_text(body, encoding="utf-8")
                    with self.assertRaisesRegex(
                        release.ReleaseError, f"{relative_path}:1="
                    ):
                        release.validate_live_dependency_examples(root, "0.3.12")

    def test_live_dependency_scan_accepts_current_and_frozen_history(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            files = {
                Path("README.md"): (
                    'rvoip = { version = "0.3.12", features = ["sip"] }\n'
                    'rvoip-sip = "=0.3.12"\n'
                    "rvoip-core = { workspace = true }\n"
                ),
                Path("crates/a/src/lib.rs"): '/// rvoip-a = "0.3.12"\n',
                Path("CHANGELOG.md"): 'rvoip-sip = "0.3.1"\n',
                Path("crates/a/MIGRATION_0.3.5.md"): 'rvoip-a = "0.3.5"\n',
                Path("docs/MIGRATING_0.4.md"): 'rvoip-sip = "0.4"\n',
                Path("crates/sip/rvoip-sip/docs/releases/0.3.9.md"): (
                    'rvoip-sip = "0.3.9"\n'
                ),
                Path("target/doc/README.md"): 'rvoip-sip = "0.1.0"\n',
                Path("sdk/node_modules/x/README.md"): 'rvoip-sip = "0.1.0"\n',
            }
            for relative_path, body in files.items():
                path = root / relative_path
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(body, encoding="utf-8")
            release.validate_live_dependency_examples(root, "0.3.12")

    def test_active_release_metadata_rejects_duplicate_paths(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            with mock.patch.object(
                release,
                "ACTIVE_RELEASE_METADATA_FILES",
                (Path("README.md"), Path("README.md")),
            ):
                with self.assertRaisesRegex(release.ReleaseError, "duplicate paths"):
                    release.validate_active_release_metadata(root, "0.3.9")

    def test_release_notes_reject_candidate_only_markers(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            path = root / "docs/release/RELEASE_NOTES_NEXT.md"
            path.parent.mkdir(parents=True)
            path.write_text(
                "# rvoip 0.3.10 Candidate Release Notes\n"
                "Jambonz OSS\n## Performance evaluation\nmetrics\n"
                "## Qualification record\n"
                "**Pending.** protected run\n",
                encoding="utf-8",
            )
            with self.assertRaisesRegex(
                release.ReleaseError, "candidate-only qualification markers"
            ):
                release.validate_release_notes_final(root, "0.3.10")

    def test_release_notes_reject_prepare_placeholders(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            path = root / "docs/release/RELEASE_NOTES_NEXT.md"
            path.parent.mkdir(parents=True)
            path.write_text(
                "# rvoip 0.3.10 Release Notes\n"
                "RELEASE-NOTES-TODO: say what this release adds.\n"
                "Jambonz OSS\n## Performance evaluation\nmetrics\n"
                "## Qualification record\n"
                "The protected exact-candidate run passed.\n",
                encoding="utf-8",
            )
            with self.assertRaisesRegex(release.ReleaseError, "RELEASE-NOTES-TODO"):
                release.validate_release_notes_final(root, "0.3.10")

    def test_release_notes_reject_a_crate_count_the_tree_does_not_publish(self) -> None:
        # 0.5.4's prepared notes still said "48 public crates" from 0.5.3.
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "scripts").mkdir()
            (root / "scripts/release.py").write_text("EXPECTED_PACKAGE_COUNT = 49\n")
            path = root / "docs/release/RELEASE_NOTES_NEXT.md"
            path.parent.mkdir(parents=True)
            body = (
                "# rvoip 0.3.10 Release Notes\n"
                "The workspace publishes all {count} public crates together.\n"
                "Jambonz OSS\n## Performance evaluation\nmetrics\n"
                "## Qualification record\n"
                "The protected exact-candidate run passed.\n"
            )
            path.write_text(body.format(count=48), encoding="utf-8")
            with self.assertRaisesRegex(release.ReleaseError, r"\[48\].*publishes 49"):
                release.validate_release_notes_final(root, "0.3.10")
            path.write_text(body.format(count=49), encoding="utf-8")
            release.validate_release_notes_final(root, "0.3.10")

    def test_metadata_bump_leaves_marked_release_notes_blocks_alone(self) -> None:
        # A qualification record filled for 0.3.10 names 0.3.10. That used to
        # make the whole file look candidate-aware, so the heading kept 0.3.9.
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            path = root / "docs/release/RELEASE_NOTES_NEXT.md"
            path.parent.mkdir(parents=True)
            path.write_text(
                "# rvoip 0.3.9 Release Notes\n\n"
                "**NOT RUN for 0.3.9.**\n\n"
                "<!-- generated:changes:start -->\n"
                "- 0.3.9 rejected such an offer; it is now accepted. (#1)\n"
                "<!-- generated:changes:end -->\n\n"
                "<!-- generated:qualification:start -->\n"
                "The `0.3.10` version-bump commit must pass the same profile.\n"
                "<!-- generated:qualification:end -->\n",
                encoding="utf-8",
            )
            relative = Path("docs/release/RELEASE_NOTES_NEXT.md")
            with mock.patch.object(release, "ACTIVE_RELEASE_METADATA_FILES", (relative,)):
                edits = release.planned_release_metadata_edits(root, "0.3.9", "0.3.10")
            updated = edits[path].decode()
            self.assertTrue(updated.startswith("# rvoip 0.3.10 Release Notes\n"))
            self.assertIn("**NOT RUN for 0.3.10.**", updated)
            self.assertIn("- 0.3.9 rejected such an offer", updated)
            self.assertIn("The `0.3.10` version-bump commit", updated)

    def test_marked_block_segments_round_trip(self) -> None:
        text = "a\n<!-- x:y:start -->\nb\n<!-- x:y:end -->\nc<!-- p:q:start -->d<!-- p:q:end -->"
        segments = release.marked_block_segments(text)
        self.assertEqual("".join(segment for segment, _ in segments), text)
        self.assertEqual(
            [segment for segment, marked in segments if marked],
            ["<!-- x:y:start -->\nb\n<!-- x:y:end -->", "<!-- p:q:start -->d<!-- p:q:end -->"],
        )

    def write_changelog(self, root: Path, text: str) -> Path:
        path = root / "CHANGELOG.md"
        path.write_text(text, encoding="utf-8")
        return path

    def test_prepare_moves_unreleased_entries_under_the_release_heading(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            path = self.write_changelog(
                root,
                "# Changelog\n\n## Unreleased\n\n### Media\n\n- Fixed tones.\n\n"
                "## 0.3.12\n\n- Older.\n",
            )
            edits = release.planned_changelog_edits(
                root, "0.4.0", today=release.dt.date(2026, 10, 8)
            )
            self.assertEqual(
                edits[path].decode(),
                "# Changelog\n\n## Unreleased\n\n## 0.4.0 \u2014 2026-10-08\n\n"
                "### Media\n\n- Fixed tones.\n\n## 0.3.12\n\n- Older.\n",
            )
            path.write_bytes(edits[path])
            release.validate_changelog_release(root, "0.4.0")
            # Preparing again finds the section already written.
            self.assertEqual(release.planned_changelog_edits(root, "0.4.0"), {})

    def test_prepare_refuses_an_empty_unreleased_section(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            for body in ("", "### Media\n\n", "<!-- add entries here -->\n"):
                self.write_changelog(
                    root, f"# Changelog\n\n## Unreleased\n\n{body}## 0.3.12\n\n- Older.\n"
                )
                with self.assertRaisesRegex(release.ReleaseError, "no entries under"):
                    release.planned_changelog_edits(root, "0.4.0")

    def test_prepare_accepts_a_hand_written_release_section(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            self.write_changelog(
                root, "# Changelog\n\n## Unreleased\n\n## 0.4.0\n\n- Done.\n"
            )
            self.assertEqual(release.planned_changelog_edits(root, "0.4.0"), {})

    def test_prepare_refuses_entries_in_both_places(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            self.write_changelog(
                root,
                "# Changelog\n\n## Unreleased\n\n- New.\n\n## 0.4.0\n\n- Done.\n",
            )
            with self.assertRaisesRegex(release.ReleaseError, "both"):
                release.planned_changelog_edits(root, "0.4.0")

    def test_release_validation_requires_a_described_version(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            self.write_changelog(root, "# Changelog\n\n## Unreleased\n\n- New.\n")
            with self.assertRaisesRegex(release.ReleaseError, "no '## 0.4.0' section"):
                release.validate_changelog_release(root, "0.4.0")
            self.write_changelog(
                root, "# Changelog\n\n## 0.4.0 \u2014 2026-10-08\n\n### Media\n\n## 0.3.12\n- x\n"
            )
            with self.assertRaisesRegex(release.ReleaseError, "is empty"):
                release.validate_changelog_release(root, "0.4.0")
            # A section for a different release does not satisfy this one.
            with self.assertRaisesRegex(release.ReleaseError, "no '## 0.3.1' section"):
                release.validate_changelog_release(root, "0.3.1")

    def test_repository_changelog_describes_the_workspace_version(self) -> None:
        version = tomllib.loads((SCRIPT.parent.parent / "Cargo.toml").read_text(encoding="utf-8"))[
            "workspace"
        ]["package"]["version"]
        release.validate_changelog_release(SCRIPT.parent.parent, version)

    def test_release_notes_accept_final_protected_evidence(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            path = root / "docs/release/RELEASE_NOTES_NEXT.md"
            path.parent.mkdir(parents=True)
            path.write_text(
                "# rvoip 0.3.10 Release Notes\n"
                "Jambonz OSS\n## Performance evaluation\nmetrics\n"
                "## Qualification record\n"
                "The protected exact-candidate run passed.\n",
                encoding="utf-8",
            )
            release.validate_release_notes_final(root, "0.3.10")

    def test_member_dependency_versions_reject_stale_renamed_requirement(
        self,
    ) -> None:
        packages = {
            "rvoip-rtc": package("rvoip-rtc", "0.3.3"),
            "rvoip-webrtc-stack": package(
                "rvoip-webrtc-stack",
                "0.3.3",
                [
                    {
                        "name": "rvoip-rtc",
                        "rename": "rtc",
                        "req": "^0.3.2",
                        "kind": None,
                    }
                ],
            ),
        }
        with self.assertRaisesRegex(
            release.ReleaseError,
            r"rvoip-webrtc-stack -> rtc \(rvoip-rtc\)@\^0\.3\.2",
        ):
            release.validate_member_dependency_versions(packages, "0.3.3")

    def test_member_dependency_versions_accept_current_and_path_only_dev(
        self,
    ) -> None:
        packages = {
            "rvoip-rtc": package("rvoip-rtc", "0.3.3"),
            "rvoip-webrtc-stack": package(
                "rvoip-webrtc-stack",
                "0.3.3",
                [
                    {
                        "name": "rvoip-rtc",
                        "rename": "rtc",
                        "req": "^0.3.3",
                        "kind": None,
                    },
                    {
                        "name": "rvoip-rtc",
                        "rename": None,
                        "req": "*",
                        "kind": "dev",
                    },
                ],
            ),
        }
        release.validate_member_dependency_versions(packages, "0.3.3")

    def test_checksum_safe_resume(self) -> None:
        release.assert_existing_checksum(
            "demo", "0.3.0", "abc", {"checksum": "abc"}
        )
        with self.assertRaises(release.ReleaseError):
            release.assert_existing_checksum(
                "demo", "0.3.0", "abc", {"checksum": "def"}
            )

    def test_package_file_manifest_is_hashed_and_rejects_unsafe_paths(self) -> None:
        class FakeLog:
            def __init__(self, output: str):
                self.output = output
                self.events: list[tuple[str, dict]] = []

            def command_capture(self, argv: list[str], cwd: Path) -> str:
                return self.output

            def event(self, kind: str, **values: object) -> None:
                self.events.append((kind, values))

        safe = FakeLog(
            ".cargo_vcs_info.json\nCargo.lock\nCargo.toml\n"
            "Cargo.toml.orig\nREADME.md\nsrc/lib.rs\n"
        )
        paths, digest = release.package_file_manifest(
            Path("/repo"), "demo", "0.3.0", safe
        )
        self.assertEqual(paths[-1], "src/lib.rs")
        self.assertEqual(len(digest), 64)
        self.assertEqual(safe.events[0][0], "package-file-manifest")

        unsafe = FakeLog("Cargo.toml\nCargo.toml.orig\n../secret\n")
        with self.assertRaises(release.ReleaseError):
            release.package_file_manifest(
                Path("/repo"), "demo", "0.3.0", unsafe
            )

    def test_verification_receipt_allows_deferred_archive_hashes(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            receipt_path = (
                root / "target/release-logs/0.3.0/verification.json"
            )
            receipt_path.parent.mkdir(parents=True)
            receipt_path.write_text(
                json.dumps(
                    {
                        "schema": release.VERIFICATION_RECEIPT_SCHEMA,
                        "version": "0.3.0",
                        "git_commit": "abc",
                        "package_count": 2,
                        "ordered_packages": ["leaf", "dependent"],
                        "package_sha256": {"leaf": "a" * 64},
                        "package_file_manifest_sha256": {
                            "leaf": "b" * 64,
                            "dependent": "c" * 64,
                        },
                        "beta_qualification": {
                            "mode": "strict",
                            "disposition": "RELEASE-CANDIDATE",
                            "strict_automated_status": "PASS",
                        },
                        "verification_scope": {
                            "mode": "full",
                            "workspace_manifest": "PASS",
                            "workspace_compile": "PASS",
                            "workspace_tests": "PASS",
                            "workspace_doctests": "PASS",
                            "beta_suite": "PASS",
                            "targeted_commands": [],
                            "postgresql_evidence": None,
                            "package_file_manifests": "PASS",
                            "package_archives": (
                                "VERIFIED-WHEN-REGISTRY-RESOLVABLE"
                            ),
                        },
                    }
                )
            )
            receipt = release.read_verification_receipt(
                root, "0.3.0", "abc", ["leaf", "dependent"]
            )
            self.assertEqual(set(receipt["package_sha256"]), {"leaf"})

    def test_remote_qualification_is_exact_commit_catalog_and_profile_bound(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            catalog_path = root / "scripts/release/gates.json"
            catalog_path.parent.mkdir(parents=True)
            gate_ids = [f"core.gate-{index}" for index in range(45)]
            catalog = {
                "schema": release.REMOTE_GATE_CATALOG_SCHEMA,
                "profiles": {"remote-release": gate_ids},
                "remote_release_legacy_coverage": {
                    "required_legacy_count": 108,
                    "profile_legacy_count": 108,
                    "unautomated_legacy_ids": [],
                },
            }
            catalog_path.write_text(json.dumps(catalog))
            head = "a" * 40
            aggregate = root / "aggregate.json"
            payload = {
                "schema": release.REMOTE_QUALIFICATION_SCHEMA,
                "status": "PASS",
                "failures": [],
                "candidate_sha": head,
                "profile": "remote-release",
                "catalog_sha256": release.canonical_json_sha256(catalog),
                "gate_count": len(gate_ids),
                "fresh_count": 4,
                "reused_count": len(gate_ids) - 4,
                "accepted_gates": [{"gate_id": gate_id} for gate_id in gate_ids],
            }
            aggregate.write_text(json.dumps(payload))
            qualification = release.verify_remote_qualification(
                root, "0.3.6", head, str(aggregate), mock.Mock()
            )
            self.assertEqual(qualification["mode"], "remote-release")
            self.assertEqual(qualification["gate_count"], len(gate_ids))

            catalog["remote_release_legacy_coverage"]["unautomated_legacy_ids"] = [
                "legacy.missing"
            ]
            catalog["remote_release_legacy_coverage"]["profile_legacy_count"] = 107
            catalog_path.write_text(json.dumps(catalog))
            payload["catalog_sha256"] = release.canonical_json_sha256(catalog)
            aggregate.write_text(json.dumps(payload))
            with self.assertRaises(release.ReleaseError):
                release.verify_remote_qualification(
                    root, "0.3.6", head, str(aggregate), mock.Mock()
                )

            payload["candidate_sha"] = "b" * 40
            aggregate.write_text(json.dumps(payload))
            with self.assertRaises(release.ReleaseError):
                release.verify_remote_qualification(
                    root, "0.3.6", head, str(aggregate), mock.Mock()
                )

    def test_patch_smoke_qualification_requires_exact_complete_evidence(self) -> None:
        catalog = json.loads((SCRIPT.parent / "release/gates.json").read_text())
        ids = catalog["profiles"]["release-patch-smoke"]
        head = "a" * 40
        payload = {
            "schema": release.REMOTE_QUALIFICATION_SCHEMA, "status": "PASS", "failures": [],
            "profile": "release-patch-smoke", "candidate_sha": head,
            "catalog_sha256": release.canonical_json_sha256(catalog),
            "gate_count": len(ids), "fresh_count": len(ids), "reused_count": 0,
            "accepted_gates": [{"gate_id": key} for key in ids],
        }
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            path = root / "scripts/release/gates.json"
            path.parent.mkdir(parents=True)
            path.write_text(json.dumps(catalog))
            aggregate = root / "aggregate.json"
            aggregate.write_text(json.dumps(payload))
            result = release.verify_remote_qualification(root, "0.5.1", head, str(aggregate), mock.Mock())
            self.assertEqual(result["profile"], "release-patch-smoke")
            for version in ("0.5.0", "0.6.0", "1.0.0"):
                with self.assertRaises(release.ReleaseError):
                    release.verify_remote_qualification(root, version, head, str(aggregate), mock.Mock())
            for override in ({"candidate_sha": "b" * 40}, {"catalog_sha256": "f" * 64},
                             {"accepted_gates": payload["accepted_gates"][:-1]},
                             {"status": "FAIL"}, {"failures": ["failed test"]}):
                aggregate.write_text(json.dumps({**payload, **override}))
                with self.assertRaises(release.ReleaseError):
                    release.verify_remote_qualification(root, "0.5.1", head, str(aggregate), mock.Mock())

    def test_remote_qualification_cli_is_mutually_exclusive(self) -> None:
        parser = release.parser()
        with contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit):
            parser.parse_args(
                [
                    "verify",
                    "--version",
                    "0.3.6",
                    "--beta-report-root",
                    "strict",
                    "--remote-qualification",
                    "aggregate.json",
                ]
            )

    def test_beta_exception_is_explicit_and_hash_bound(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            attestation = root / "exception-attestation.json"
            attestation.write_text(
                json.dumps(
                    {
                        "release": {
                            "version": "0.3.3",
                            "disposition": "APPROVED-WITH-EXCEPTION",
                            "strict_automated_status": "NON-RC",
                        }
                    }
                )
            )
            log = mock.Mock()
            qualification = release.verify_beta_reporting(
                root,
                "0.3.3",
                None,
                str(attestation),
                None,
                log,
            )
            self.assertEqual(qualification["mode"], "owner-approved-exception")
            self.assertEqual(
                qualification["disposition"], "APPROVED-WITH-EXCEPTION"
            )
            self.assertEqual(qualification["strict_automated_status"], "NON-RC")
            self.assertEqual(
                qualification["attestation_sha256"],
                release.hashlib.sha256(attestation.read_bytes()).hexdigest(),
            )
            command = log.command.call_args.args[0]
            self.assertIn("release_exception_attestation.py", command[1])
            self.assertEqual(command[-2:], ["--version", "0.3.3"])

    def test_strict_and_exception_beta_inputs_are_mutually_exclusive(self) -> None:
        with self.assertRaises(release.ReleaseError):
            release.verify_beta_reporting(
                Path("/repo"),
                "0.3.3",
                "/tmp/strict-report",
                "/tmp/exception.json",
                None,
                mock.Mock(),
            )

    def test_current_protected_reports_replace_stale_legacy_beta_docs(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            docs = root / "crates/sip/rvoip-sip/docs"
            docs.mkdir(parents=True)
            attestation = docs / "QUALIFICATION_REPORT_ATTESTATION.json"
            attestation.write_text("{}")
            (docs / "QUALIFICATION_SUMMARY.json").write_text(
                json.dumps(
                    {
                        "schema": release.REMOTE_REPORT_SUMMARY_SCHEMA,
                        "release": {
                            "version": "0.3.9",
                            "candidate_sha": "a" * 40,
                        },
                        "qualification": {
                            "profile": "remote-release",
                            "status": "PASS",
                            "gate_count": 208,
                            "fresh_count": 208,
                            "reused_count": 0,
                            "legacy_required_count": 108,
                            "legacy_covered_count": 108,
                        },
                    }
                )
            )
            log = mock.Mock()
            qualification = release.verify_beta_reporting(
                root, "0.3.9", None, None, None, log
            )
            self.assertEqual(qualification["mode"], "strict")
            self.assertEqual(qualification["format"], "protected-remote-report")
            self.assertEqual(qualification["git_commit"], "a" * 40)
            self.assertEqual(qualification["gate_count"], 208)
            command = log.command.call_args.args[0]
            self.assertIn("render_qualification_reports.py", command[1])
            self.assertEqual(command[-2:], ["--directory", str(docs)])

    def test_current_protected_reports_reject_wrong_release_version(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            docs = root / "crates/sip/rvoip-sip/docs"
            docs.mkdir(parents=True)
            (docs / "QUALIFICATION_REPORT_ATTESTATION.json").write_text("{}")
            (docs / "QUALIFICATION_SUMMARY.json").write_text(
                json.dumps(
                    {
                        "schema": release.REMOTE_REPORT_SUMMARY_SCHEMA,
                        "release": {
                            "version": "0.3.8",
                            "candidate_sha": "a" * 40,
                        },
                        "qualification": {
                            "profile": "remote-release",
                            "status": "PASS",
                            "gate_count": 208,
                            "fresh_count": 208,
                            "reused_count": 0,
                            "legacy_required_count": 108,
                            "legacy_covered_count": 108,
                        },
                    }
                )
            )
            with self.assertRaisesRegex(release.ReleaseError, "do not qualify"):
                release.verify_beta_reporting(
                    root, "0.3.9", None, None, None, mock.Mock()
                )

    def test_carry_forward_is_explicit_hash_bound_and_not_a_beta_pass(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            attestation = root / "carry-forward-attestation.json"
            attestation.write_text(
                json.dumps(
                    {
                        "release": {
                            "version": "0.3.4",
                            "disposition": "OWNER-APPROVED-CARRY-FORWARD",
                            "beta_suite": "NOT-RERUN",
                        },
                        "inherited_beta_background": {
                            "version": "0.3.2",
                            "disposition": "APPROVED-WITH-EXCEPTION",
                            "strict_automated_status": "NON-RC",
                        },
                        "current_evidence": {
                            "canonical_2k": {"status": "PASS"}
                        },
                    }
                )
            )
            log = mock.Mock()
            qualification = release.verify_beta_reporting(
                root,
                "0.3.4",
                None,
                None,
                str(attestation),
                log,
            )
            self.assertEqual(
                qualification["mode"], "owner-approved-carry-forward"
            )
            self.assertEqual(
                qualification["strict_automated_status"], "NOT-RERUN"
            )
            self.assertEqual(
                qualification["current_workspace_verification"], "PASS"
            )
            self.assertEqual(
                qualification["attestation_sha256"],
                release.hashlib.sha256(attestation.read_bytes()).hexdigest(),
            )
            command = log.command.call_args.args[0]
            self.assertIn("release_carry_forward_attestation.py", command[1])
            self.assertEqual(command[-2:], ["--version", "0.3.4"])

    def test_carry_forward_receipt_requires_exact_bounded_claims(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            receipt_path = root / "target/release-logs/0.3.4/verification.json"
            receipt_path.parent.mkdir(parents=True)
            attestation = root / "carry-forward-attestation.json"
            attestation.write_text("{}")
            attestation_sha256 = release.hashlib.sha256(
                attestation.read_bytes()
            ).hexdigest()
            receipt = {
                "schema": release.VERIFICATION_RECEIPT_SCHEMA,
                "version": "0.3.4",
                "git_commit": "a" * 40,
                "package_count": 1,
                "ordered_packages": ["rvoip"],
                "package_sha256": {},
                "package_file_manifest_sha256": {"rvoip": "b" * 64},
                "beta_qualification": {
                    "mode": "owner-approved-carry-forward",
                    "disposition": "OWNER-APPROVED-CARRY-FORWARD",
                    "strict_automated_status": "NOT-RERUN",
                    "current_workspace_verification": "PASS",
                    "inherited_beta_background": {
                        "version": "0.3.2",
                        "disposition": "APPROVED-WITH-EXCEPTION",
                        "strict_automated_status": "NON-RC",
                    },
                    "current_canonical_2k": {"status": "PASS"},
                    "attestation_path": attestation.name,
                    "attestation_sha256": attestation_sha256,
                },
                "verification_scope": {
                    "mode": "full",
                    "workspace_manifest": "PASS",
                    "workspace_compile": "PASS",
                    "workspace_tests": "PASS",
                    "workspace_doctests": "PASS",
                    "beta_suite": "OWNER-APPROVED-CARRY-FORWARD",
                    "targeted_commands": [],
                    "postgresql_evidence": None,
                    "package_file_manifests": "PASS",
                    "package_archives": "VERIFIED-WHEN-REGISTRY-RESOLVABLE",
                },
            }
            receipt_path.write_text(json.dumps(receipt))
            with mock.patch.object(
                release, "run", return_value=mock.Mock(returncode=0)
            ):
                release.read_verification_receipt(
                    root, "0.3.4", "a" * 40, ["rvoip"]
                )
                for label, mutate in (
                    (
                        "beta relabeled pass",
                        lambda value: value["beta_qualification"].update(
                            {"strict_automated_status": "PASS"}
                        ),
                    ),
                    (
                        "inherited relabeled pass",
                        lambda value: value["beta_qualification"][
                            "inherited_beta_background"
                        ].update({"strict_automated_status": "PASS"}),
                    ),
                    (
                        "canonical missing",
                        lambda value: value["beta_qualification"].update(
                            {"current_canonical_2k": {"status": "MISSING"}}
                        ),
                    ),
                ):
                    with self.subTest(label=label):
                        candidate = json.loads(json.dumps(receipt))
                        mutate(candidate)
                        receipt_path.write_text(json.dumps(candidate))
                        with self.assertRaises(release.ReleaseError):
                            release.read_verification_receipt(
                                root, "0.3.4", "a" * 40, ["rvoip"]
                            )

                receipt_path.write_text(json.dumps(receipt))
                attestation.write_text("altered")
                with self.assertRaises(release.ReleaseError):
                    release.read_verification_receipt(
                        root, "0.3.4", "a" * 40, ["rvoip"]
                    )

    def test_carry_forward_cli_is_mutually_exclusive(self) -> None:
        parser = release.parser()
        with contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit):
            parser.parse_args(
                [
                    "verify",
                    "--version",
                    "0.3.4",
                    "--beta-report-root",
                    "strict",
                    "--beta-carry-forward-attestation",
                    "carry-forward.json",
                ]
            )

    def test_targeted_delta_attestation_is_exact_and_commit_bound(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            attestation, base, head, _ = targeted_attestation_fixture(root)
            qualification, commands = release.verify_targeted_delta_attestation(
                root,
                "0.3.3",
                head,
                str(attestation),
                mock.Mock(),
            )
            self.assertEqual(qualification["mode"], "targeted-delta")
            self.assertEqual(qualification["base_commit"], base)
            self.assertEqual(
                qualification["vcon_schema_commit"],
                release.VCON_SCHEMA_COMMIT,
            )
            self.assertEqual(
                [name for name, _ in commands],
                [name for name, _ in release.TARGETED_DELTA_COMMANDS],
            )
            self.assertEqual(
                qualification["postgresql"]["status"], "ATTESTED-PASS"
            )

    def test_targeted_postgres_command_opts_into_live_database_tests(self) -> None:
        self.assertIn(
            "core-store,live-tests",
            release.TARGETED_POSTGRES_COMMAND,
        )

    def test_targeted_delta_rejects_path_command_and_postgres_drift(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            attestation, _, head, payload = targeted_attestation_fixture(root)
            mutations = {
                "changed path": lambda value: value.update(
                    {"allowed_changed_paths": ["other.txt"]}
                ),
                "missing base": lambda value: value["release"].update(
                    {"base_commit": "0" * 40}
                ),
                "schema commit": lambda value: value["release"].update(
                    {"vcon_schema_commit": "1" * 40}
                ),
                "command argv": lambda value: value["commands"][0].update(
                    {"argv": ["cargo", "test"]}
                ),
                "postgres commit": lambda value: value["postgresql"][
                    "command"
                ].update({"git_commit": "0" * 40}),
                "postgres not ephemeral": lambda value: value["postgresql"].update(
                    {"ephemeral_database": False}
                ),
            }
            for label, mutate in mutations.items():
                with self.subTest(label=label):
                    candidate = json.loads(json.dumps(payload))
                    mutate(candidate)
                    attestation.write_text(json.dumps(candidate))
                    with self.assertRaises(release.ReleaseError):
                        release.verify_targeted_delta_attestation(
                            root,
                            "0.3.3",
                            head,
                            str(attestation),
                            mock.Mock(),
                        )

    def test_targeted_delta_enforces_hard_path_policy_and_evidence_schema(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            attestation, _, head, payload = targeted_attestation_fixture(root)

            evidence_path = root / payload["postgresql"]["evidence"]["path"]
            evidence = json.loads(evidence_path.read_text())
            evidence["schema"] = "self-declared-schema"
            evidence_path.write_text(json.dumps(evidence))
            payload["postgresql"]["evidence"]["sha256"] = (
                release.hashlib.sha256(evidence_path.read_bytes()).hexdigest()
            )
            attestation.write_text(json.dumps(payload))
            with self.assertRaises(release.ReleaseError):
                release.verify_targeted_delta_attestation(
                    root, "0.3.3", head, str(attestation), mock.Mock()
                )

            unrelated = root / "crates/sip/unrelated.rs"
            unrelated.parent.mkdir(parents=True)
            unrelated.write_text("not part of the vCon delta\n")
            release.run(
                ["git", "add", unrelated.relative_to(root).as_posix()], cwd=root
            )
            release.run(["git", "commit", "-m", "unrelated"], cwd=root)
            new_head = release.git_output(root, "rev-parse", "HEAD")
            payload["release"]["git_commit"] = new_head
            payload["allowed_changed_paths"] = [
                "crates/sip/unrelated.rs",
                "docs/PRD.md",
            ]
            for command in payload["commands"]:
                command["git_commit"] = new_head
            payload["postgresql"]["command"]["git_commit"] = new_head
            evidence.update(
                {
                    "schema": release.TARGETED_POSTGRES_EVIDENCE_SCHEMA,
                    "git_commit": new_head,
                }
            )
            evidence_path.write_text(json.dumps(evidence))
            payload["postgresql"]["evidence"]["sha256"] = (
                release.hashlib.sha256(evidence_path.read_bytes()).hexdigest()
            )
            attestation.write_text(json.dumps(payload))
            with self.assertRaises(release.ReleaseError):
                release.verify_targeted_delta_attestation(
                    root, "0.3.3", new_head, str(attestation), mock.Mock()
                )

    def test_targeted_delta_allows_only_metadata_files_outside_vcon_scope(
        self,
    ) -> None:
        self.assertTrue(
            release.targeted_delta_path_allowed(
                "crates/webrtc/rvoip-webrtc-stack/Cargo.toml"
            )
        )
        self.assertTrue(
            release.targeted_delta_path_allowed(
                "crates/sip/rvoip-sip/Cargo.toml"
            )
        )
        self.assertFalse(
            release.targeted_delta_path_allowed(
                "crates/webrtc/rvoip-webrtc-stack/src/lib.rs"
            )
        )
        self.assertFalse(
            release.targeted_delta_path_allowed(
                "crates/sip/rvoip-sip/src/lib.rs"
            )
        )

    def test_targeted_delta_requires_timezone_aware_approval(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            attestation, _, head, payload = targeted_attestation_fixture(root)
            payload["approval"]["approved_at"] = "2026-07-29T00:00:00"
            attestation.write_text(json.dumps(payload))
            with self.assertRaises(release.ReleaseError):
                release.verify_targeted_delta_attestation(
                    root, "0.3.3", head, str(attestation), mock.Mock()
                )

    def test_targeted_delta_receipt_is_accepted_without_full_test_claims(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            receipt_path = (
                root / "target/release-logs/0.3.3/verification.json"
            )
            receipt_path.parent.mkdir(parents=True)
            postgres = {
                "status": "ATTESTED-PASS",
                "live_database": True,
                "ephemeral_database": True,
                "server_version": "PostgreSQL 17.2",
                "environment": {
                    "provider": "temporary-test-service",
                    "image": "postgres:17.2",
                    "database": "rvoip_vcon_test",
                    "run_id": "release-test-001",
                },
                "recorded_at": "2026-07-29T00:00:00Z",
                "command": list(release.TARGETED_POSTGRES_COMMAND),
                "evidence_path": "postgres-live.log",
                "evidence_sha256": "d" * 64,
            }
            receipt_path.write_text(
                json.dumps(
                    {
                        "schema": release.VERIFICATION_RECEIPT_SCHEMA,
                        "version": "0.3.3",
                        "git_commit": "a" * 40,
                        "package_count": 1,
                        "ordered_packages": ["rvoip-vcon"],
                        "package_sha256": {},
                        "package_file_manifest_sha256": {
                            "rvoip-vcon": "b" * 64,
                        },
                        "beta_qualification": {
                            "mode": "targeted-delta",
                            "disposition": "APPROVED-TARGETED-DELTA",
                            "strict_automated_status": "NOT-RERUN",
                            "workspace_test_status": "TARGETED-ONLY",
                            "base_commit": "c" * 40,
                            "vcon_schema_commit": release.VCON_SCHEMA_COMMIT,
                            "changed_paths": ["docs/PRD.md"],
                            "changed_path_count": 1,
                            "targeted_command_count": len(
                                release.TARGETED_DELTA_COMMANDS
                            ),
                            "attestation_sha256": "e" * 64,
                            "postgresql": postgres,
                        },
                        "verification_scope": {
                            "mode": "targeted-delta",
                            "workspace_manifest": "PASS",
                            "workspace_compile": "PASS",
                            "workspace_tests": "NOT-RERUN",
                            "workspace_doctests": "NOT-RERUN",
                            "beta_suite": "NOT-RERUN",
                            "targeted_commands": [
                                {
                                    "name": name,
                                    "argv": list(argv),
                                    "exit_status": 0,
                                }
                                for name, argv in release.TARGETED_DELTA_COMMANDS
                            ],
                            "postgresql_evidence": postgres,
                            "package_file_manifests": "PASS",
                            "package_archives": (
                                "VERIFIED-WHEN-REGISTRY-RESOLVABLE"
                            ),
                        },
                    }
                )
            )
            receipt = release.read_verification_receipt(
                root, "0.3.3", "a" * 40, ["rvoip-vcon"]
            )
            self.assertEqual(
                receipt["verification_scope"]["workspace_tests"],
                "NOT-RERUN",
            )

            receipt["verification_scope"]["workspace_tests"] = "PASS"
            receipt_path.write_text(json.dumps(receipt))
            with self.assertRaises(release.ReleaseError):
                release.read_verification_receipt(
                    root, "0.3.3", "a" * 40, ["rvoip-vcon"]
                )

    def test_targeted_delta_cli_is_mutually_exclusive(self) -> None:
        parser = release.parser()
        with contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit):
            parser.parse_args(
                [
                    "verify",
                    "--version",
                    "0.3.3",
                    "--beta-report-root",
                    "strict",
                    "--targeted-delta-attestation",
                    "targeted.json",
                ]
            )

    def test_qualified_head_requires_remote_qualification(self) -> None:
        with self.assertRaisesRegex(
            release.ReleaseError, "requires an exact --remote-qualification"
        ):
            release.verify(
                Path("/repo"),
                "0.3.6",
                None,
                None,
                None,
                None,
                None,
                "a" * 40,
            )

    def test_qualified_publish_requires_remote_release_receipt(self) -> None:
        head = "a" * 40
        receipt = {
            "beta_qualification": {
                "mode": "strict",
                "git_commit": head,
            }
        }
        with (
            mock.patch.object(release, "ensure_release_state", return_value=head),
            mock.patch.object(release, "validate_workspace", return_value=({}, [])),
            mock.patch.object(
                release, "read_verification_receipt", return_value=receipt
            ),
            self.assertRaisesRegex(
                release.ReleaseError, "matching remote-release evidence"
            ),
        ):
            release.publish(
                Path("/repo"),
                "0.3.6",
                execute=False,
                qualified_head=head,
            )

    def test_topological_levels_publish_dependencies_first(self) -> None:
        def package(name: str, *deps: str) -> dict:
            return {
                "name": name,
                "dependencies": [{"name": dep, "kind": None, "req": "^1.0.0"} for dep in deps],
            }

        packages = {
            "core": package("core"),
            "traits": package("traits"),
            "sip": package("sip", "core", "traits"),
            "media": package("media", "core"),
            "facade": package("facade", "sip", "media"),
        }
        self.assertEqual(
            release.topological_levels(packages),
            [["core", "traits"], ["media", "sip"], ["facade"]],
        )
        packages["core"] = package("core", "facade")
        with self.assertRaisesRegex(release.ReleaseError, "cycle"):
            release.topological_levels(packages)

    def test_release_packaging_assembles_while_the_gate_verifies(self) -> None:
        source = SCRIPT.read_text()
        package_release = source.split("def package_release(", 1)[1].split("\ndef ", 1)[0]
        package_check = source.split("def package_check(", 1)[1].split("\ndef ", 1)[0]
        self.assertIn('"--no-verify"', package_release)
        self.assertNotIn('"--no-verify"', package_check)
        catalog = json.loads((SCRIPT.parent / "release/gates.json").read_text())
        gate = next(g for g in catalog["gates"] if g["id"] == "package.archives")
        self.assertEqual(gate["command"], ["python3", "scripts/release.py", "package-check"])
        self.assertFalse(gate["always_fresh"])
        self.assertIn("package.archives", catalog["profiles"]["remote-release"])

    def test_release_packaging_rejects_invalid_sip_provenance_before_staging(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            output = root / "release-packages"
            log = mock.Mock()
            log.command.side_effect = [
                None,
                release.ReleaseError("invalid SIP policy provenance"),
            ]
            with (
                mock.patch.object(release, "ensure_release_state", return_value="a" * 40),
                mock.patch.object(
                    release, "validate_workspace", return_value=({}, [release.SIP_POLICY_PACKAGE])
                ),
                mock.patch.object(release, "read_verification_receipt", return_value={}),
                mock.patch.object(release, "ReleaseLog", return_value=log),
                self.assertRaisesRegex(release.ReleaseError, "invalid SIP policy provenance"),
            ):
                release.package_release(root, "0.5.2", qualified_head=None, output=output)

            archive = root / "target/package/rvoip-sip-policy-0.5.2.crate"
            log.command.assert_called_with(release.sip_policy_archive_check(archive), root)
            self.assertFalse(output.exists())

    def test_execute_publishes_only_packaged_archives(self) -> None:
        with (
            mock.patch.object(release, "ensure_release_state", return_value="a" * 40),
            mock.patch.object(release, "validate_workspace", return_value=({}, [])),
            mock.patch.object(release, "validate_release_notes_final"),
            self.assertRaisesRegex(release.ReleaseError, "pass --packages"),
        ):
            release.publish(Path("/repo"), "0.4.1", execute=True)

    def test_patch_packaging_builds_archives_while_full_profiles_reuse_the_gate(self) -> None:
        for profile in ("release-patch-smoke", "release-patch", "release-minor"):
            with self.subTest(profile=profile), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                version = "0.5.1"
                name = "rvoip-test"
                archive = root / f"target/package/{name}-{version}.crate"
                archive.parent.mkdir(parents=True)
                verification = root / f"target/release-logs/{version}/verification.json"
                verification.parent.mkdir(parents=True)
                verification.write_text("{}")
                receipt = {
                    "beta_qualification": {"profile": profile},
                    "package_file_manifest_sha256": {name: "f" * 64},
                }
                def build(argv, cwd):
                    self.assertEqual(argv[:3], ["cargo", "package", "--locked"])
                    self.assertEqual(argv[-2:], ["-p", name])
                    self.assertEqual("--no-verify" in argv, profile != "release-patch-smoke")
                    archive.write_bytes(b"verified archive")
                with (
                    mock.patch.object(release, "ensure_release_state", return_value="a" * 40),
                    mock.patch.object(release, "validate_workspace", return_value=({name: package(name, version)}, [name])),
                    mock.patch.object(release, "read_verification_receipt", return_value=receipt),
                    mock.patch.object(release.ReleaseLog, "command", side_effect=build) as command,
                ):
                    output = root / "output"
                    release.package_release(root, version, qualified_head="a" * 40, output=output)
                command.assert_called_once()
                manifest = json.loads((output / release.PACKAGE_MANIFEST_NAME).read_text())
                self.assertEqual(manifest["package_sha256"][name], release.file_sha256(archive))
                self.assertEqual((output / archive.name).read_bytes(), archive.read_bytes())

    def test_failed_patch_archive_build_cannot_produce_publishable_output(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            output = root / "output"
            with (
                mock.patch.object(release, "ensure_release_state", return_value="a" * 40),
                mock.patch.object(release, "validate_workspace", return_value=({}, [])),
                mock.patch.object(release, "read_verification_receipt", return_value={
                    "beta_qualification": {"profile": "release-patch-smoke"},
                }),
                mock.patch.object(release.ReleaseLog, "command", side_effect=release.ReleaseError("archive build failed")),
                self.assertRaisesRegex(release.ReleaseError, "archive build failed"),
            ):
                release.package_release(root, "0.5.1", qualified_head="a" * 40, output=output)
            self.assertFalse(output.exists())

    def packaged_dir(self, root: Path, head: str) -> Path:
        output = root / "packages"
        output.mkdir()
        hashes = {}
        for name in ("rvoip-a", "rvoip-b"):
            archive = output / f"{name}-0.4.1.crate"
            archive.write_bytes(name.encode())
            hashes[name] = release.file_sha256(archive)
        (output / "verification.json").write_text("{}\n")
        manifest = {
            "schema": release.PACKAGE_MANIFEST_SCHEMA,
            "version": "0.4.1",
            "git_commit": head,
            "ordered_packages": ["rvoip-a", "rvoip-b"],
            "levels": [["rvoip-a"], ["rvoip-b"]],
            "package_sha256": hashes,
            "package_file_manifest_sha256": {},
            "verification_receipt_sha256": release.file_sha256(output / "verification.json"),
        }
        (output / release.PACKAGE_MANIFEST_NAME).write_text(json.dumps(manifest))
        return output

    def test_packaged_archives_are_bound_to_commit_and_bytes(self) -> None:
        head = "a" * 40
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            output = self.packaged_dir(root, head)
            ordered = ["rvoip-a", "rvoip-b"]
            manifest = release.load_package_manifest(root, output, "0.4.1", head, ordered)
            self.assertEqual(manifest["levels"], [["rvoip-a"], ["rvoip-b"]])
            with self.assertRaisesRegex(release.ReleaseError, "do not belong"):
                release.load_package_manifest(root, output, "0.4.1", "b" * 40, ordered)
            (output / "rvoip-b-0.4.1.crate").write_bytes(b"tampered")
            with self.assertRaisesRegex(release.ReleaseError, "missing or altered"):
                release.load_package_manifest(root, output, "0.4.1", head, ordered)
            release.install_packaged_verification(root, "0.4.1", output)
            self.assertTrue((root / "target/release-logs/0.4.1/verification.json").is_file())
            (output / "verification.json").write_text("{\"changed\": true}\n")
            with self.assertRaisesRegex(release.ReleaseError, "verification receipt"):
                release.install_packaged_verification(root, "0.4.1", output)

    def test_level_publish_refuses_bytes_that_differ_from_the_dry_run(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            log = release.ReleaseLog(Path(directory), "0.4.1", "test")
            with (
                mock.patch.object(release, "crates_io_version", return_value=None),
                mock.patch.object(release, "package_artifact", return_value=(Path("x"), "f" * 64)),
                mock.patch.object(release, "cargo_publish") as upload,
                self.assertRaisesRegex(release.ReleaseError, "would not publish the dry-run archive"),
            ):
                release.publish_packaged_level(
                    Path(directory), "0.4.1", ["rvoip-a"], {"rvoip-a": "0" * 64}, log, 4
                )
            upload.assert_not_called()

    def test_level_publish_uploads_a_level_concurrently_and_resumes(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            log = release.ReleaseLog(Path(directory), "0.4.1", "test")
            hashes = {"rvoip-a": "a" * 64, "rvoip-b": "b" * 64, "rvoip-c": "c" * 64}
            remote = {"rvoip-c": {"checksum": "c" * 64}}
            with (
                mock.patch.object(release, "crates_io_version", side_effect=lambda name, _: remote.get(name)),
                mock.patch.object(
                    release, "package_artifact", side_effect=lambda root, name, version, log: (Path(name), hashes[name])
                ),
                mock.patch.object(release, "cargo_publish") as upload,
                mock.patch.object(release, "wait_for_version") as wait,
            ):
                release.publish_packaged_level(
                    Path(directory), "0.4.1", ["rvoip-a", "rvoip-b", "rvoip-c"], hashes, log, 4
                )
            self.assertEqual(sorted(call.args[1] for call in upload.call_args_list), ["rvoip-a", "rvoip-b"])
            self.assertEqual(
                sorted(call.kwargs["local_sha256"] for call in wait.call_args_list), ["a" * 64, "b" * 64]
            )

    def test_cargo_publish_backs_off_on_crates_io_rate_limits(self) -> None:
        limited = release.subprocess.CompletedProcess([], 101, stdout="error: 429 Too Many Requests")
        accepted = release.subprocess.CompletedProcess([], 0, stdout="Uploaded")
        with tempfile.TemporaryDirectory() as directory:
            log = release.ReleaseLog(Path(directory), "0.4.1", "test")
            with (
                mock.patch.object(release.subprocess, "run", side_effect=[limited, accepted]) as run,
                mock.patch.object(release.time, "sleep") as sleep,
            ):
                release.cargo_publish(Path(directory), "rvoip-a", log)
            self.assertEqual(run.call_count, 2)
            self.assertIn("--no-verify", run.call_args.args[0])
            sleep.assert_called_once_with(60)
            failed = release.subprocess.CompletedProcess([], 101, stdout="error: invalid manifest")
            with (
                mock.patch.object(release.subprocess, "run", return_value=failed),
                mock.patch.object(release.time, "sleep") as sleep,
                self.assertRaises(release.ReleaseError),
            ):
                release.cargo_publish(Path(directory), "rvoip-a", log)
            sleep.assert_not_called()

    def test_notes_final_skips_pull_requests_that_keep_the_version(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "Cargo.toml").write_text('[workspace.package]\nversion = "0.4.1"\n')
            with (
                mock.patch.object(release, "workspace_version_at", return_value="0.4.1"),
                mock.patch.object(release, "validate_release_notes_final") as final,
            ):
                release.notes_final(root, None, "base")
            final.assert_not_called()
            with (
                mock.patch.object(release, "workspace_version_at", return_value="0.4.0"),
                mock.patch.object(release, "validate_changelog_release") as changelog,
                mock.patch.object(release, "validate_release_notes_final") as final,
            ):
                release.notes_final(root, None, "base")
            changelog.assert_called_once_with(root, "0.4.1")
            final.assert_called_once_with(root, "0.4.1")

    def test_release_profile_policy_limits_smoke_to_patch_versions(self) -> None:
        self.assertEqual(
            release.required_qualification_profiles("0.4.7"),
            ("remote-release", "release-patch", "release-minor"),
        )
        self.assertEqual(release.required_qualification_profiles("0.5.0"), ("release-minor",))
        self.assertEqual(
            release.required_qualification_profiles("0.5.3"),
            ("release-patch", "release-minor", "release-patch-smoke"),
        )
        for version in ("0.6.0", "1.0.0", "2.0.0"):
            self.assertEqual(release.required_qualification_profiles(version), ("release-minor",))

    def test_visibility_timeout_fails(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            log = release.ReleaseLog(Path(directory), "0.3.0", "test")
            with (
                mock.patch.object(release, "crates_io_version", return_value=None),
                mock.patch.object(release.time, "monotonic", side_effect=[0, 2]),
                self.assertRaises(release.ReleaseError),
            ):
                release.wait_for_version(
                    "demo",
                    "0.3.0",
                    local_sha256="abc",
                    poll_seconds=0,
                    timeout_seconds=1,
                    log=log,
                )

    def test_dirty_release_state_fails_closed(self) -> None:
        with mock.patch.object(
            release, "git_output", return_value=" M Cargo.toml"
        ):
            with self.assertRaises(release.ReleaseError):
                release.ensure_release_state(
                    Path("/repo"), "0.3.0", require_no_tag=True
                )

    def test_off_main_release_state_fails_closed(self) -> None:
        with mock.patch.object(
            release, "git_output", side_effect=["", "feature"]
        ):
            with self.assertRaises(release.ReleaseError):
                release.ensure_release_state(
                    Path("/repo"), "0.3.0", require_no_tag=True
                )

    def test_credential_preflight_skips_never_published_crates(self) -> None:
        log = mock.Mock()
        exists = {"rvoip-new": False, "rvoip-old": True, "rvoip-top": True}
        with mock.patch.object(
            release, "crates_io_exists", side_effect=lambda name: exists[name]
        ):
            release.credential_preflight(
                Path("/repo"), ["rvoip-new", "rvoip-old", "rvoip-top"], log
            )
        log.command.assert_called_once_with(
            ["cargo", "owner", "--list", "rvoip-old", "--registry", "crates-io"],
            Path("/repo"),
        )

    def test_credential_preflight_fails_closed_without_a_published_crate(self) -> None:
        log = mock.Mock()
        with (
            mock.patch.object(release, "crates_io_exists", return_value=False),
            self.assertRaisesRegex(release.ReleaseError, "no workspace crate exists"),
        ):
            release.credential_preflight(Path("/repo"), ["rvoip-new"], log)
        log.command.assert_not_called()

    def test_stale_origin_main_fails_closed(self) -> None:
        completed = release.subprocess.CompletedProcess(
            ["git", "ls-remote"], 0, stdout="def\trefs/heads/main\n", stderr=""
        )
        with (
            mock.patch.object(
                release,
                "git_output",
                side_effect=["", "main", "abc"],
            ),
            mock.patch.object(release, "run", return_value=completed),
            self.assertRaises(release.ReleaseError),
        ):
            release.ensure_release_state(
                Path("/repo"), "0.3.0", require_no_tag=True
            )

    def test_qualified_ancestor_release_state_succeeds(self) -> None:
        head = "a" * 40
        remote_head = "b" * 40
        remote = release.subprocess.CompletedProcess(
            ["git", "ls-remote"],
            0,
            stdout=f"{remote_head}\trefs/heads/main\n",
            stderr="",
        )
        ancestor = release.subprocess.CompletedProcess(
            ["git", "merge-base"], 0, stdout="", stderr=""
        )
        fetched = release.subprocess.CompletedProcess(
            ["git", "fetch"], 0, stdout="", stderr=""
        )
        with (
            mock.patch.object(
                release,
                "git_output",
                side_effect=["", "main", head],
            ),
            mock.patch.object(
                release, "run", side_effect=[remote, fetched, ancestor]
            ),
        ):
            actual = release.ensure_release_state(
                Path("/repo"),
                "0.3.6",
                require_no_tag=False,
                qualified_head=head,
            )

        self.assertEqual(actual, head)

    def test_qualified_non_ancestor_release_state_fails_closed(self) -> None:
        head = "a" * 40
        remote_head = "b" * 40
        remote = release.subprocess.CompletedProcess(
            ["git", "ls-remote"],
            0,
            stdout=f"{remote_head}\trefs/heads/main\n",
            stderr="",
        )
        not_ancestor = release.subprocess.CompletedProcess(
            ["git", "merge-base"], 1, stdout="", stderr=""
        )
        fetched = release.subprocess.CompletedProcess(
            ["git", "fetch"], 0, stdout="", stderr=""
        )
        with (
            mock.patch.object(
                release,
                "git_output",
                side_effect=["", "main", head],
            ),
            mock.patch.object(
                release,
                "run",
                side_effect=[remote, fetched, not_ancestor],
            ),
            self.assertRaises(release.ReleaseError),
        ):
            release.ensure_release_state(
                Path("/repo"),
                "0.3.6",
                require_no_tag=False,
                qualified_head=head,
            )

    def test_package_count_comes_from_the_validated_tree(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            self.assertEqual(
                release.expected_package_count(root), release.EXPECTED_PACKAGE_COUNT
            )
            (root / "scripts").mkdir()
            (root / "scripts" / "release.py").write_text(
                "COUNT = 7\nEXPECTED_PACKAGE_COUNT = 48\n", encoding="utf-8"
            )
            self.assertEqual(release.expected_package_count(root), 48)
            (root / "scripts" / "release.py").write_text("# no count\n", encoding="utf-8")
            self.assertEqual(
                release.expected_package_count(root), release.EXPECTED_PACKAGE_COUNT
            )
        self.assertEqual(
            release.expected_package_count(SCRIPT.parent.parent),
            release.EXPECTED_PACKAGE_COUNT,
        )

    def test_current_workspace_has_all_50_unique_publishable_packages(self) -> None:
        root = SCRIPT.parent.parent
        workspace_version = tomllib.loads(
            (root / "Cargo.toml").read_text()
        )["workspace"]["package"]["version"]
        packages, ordered = release.validate_workspace(
            root, workspace_version, locked=True
        )
        self.assertEqual(len(packages), release.EXPECTED_PACKAGE_COUNT)
        self.assertEqual(len(ordered), 50)
        self.assertLess(ordered.index("rvoip-sip-core"), ordered.index("rvoip-sip-policy"))
        self.assertLess(ordered.index("rvoip-sip-policy"), ordered.index("rvoip-sip-transport"))
        self.assertLess(ordered.index("rvoip-sip-policy"), ordered.index("rvoip-sip"))
        self.assertLess(ordered.index("rvoip-sip"), ordered.index("rvoip"))
        # rvoip-core's tests use the testkit, which depends on rvoip-core. The
        # dev-dependency is path-only, so core still publishes first.
        self.assertLess(ordered.index("rvoip-core"), ordered.index("rvoip-testkit"))
        self.assertEqual(
            [
                (dependency["kind"], dependency["req"])
                for dependency in packages["rvoip-core"]["dependencies"]
                if dependency["name"] == "rvoip-testkit"
            ],
            [("dev", "*")],
        )
        self.assertIn("rvoip-audio-send-queue", packages)
        self.assertIn("rvoip-sip-dialog", packages)
        self.assertIn("rvoip-sip-transport", packages)
        self.assertIn("rvoip-moq", packages)
        self.assertIn("rvoip-moq-native", packages)
        self.assertIn("rvoip-moq-relay", packages)
        self.assertIn("rvoip-moq-transport", packages)
        self.assertIn("rvoip-rtc", packages)
        self.assertIn("rvoip-webex-byova", packages)
        self.assertIn("rvoip-webrtc-stack", packages)
        self.assertIn("rvoip-vapi", packages)


if __name__ == "__main__":
    unittest.main()
