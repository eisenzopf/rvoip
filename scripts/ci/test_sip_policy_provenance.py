"""Offline fixtures for the SIP policy publication boundary."""

from __future__ import annotations

import hashlib
import io
import json
from pathlib import Path
import subprocess
import sys
import tarfile
import tempfile
import unittest

import check_sip_policy_provenance as provenance


ROOT = Path(__file__).resolve().parents[2]
VALIDATOR = ROOT / "scripts/ci/check_sip_policy_provenance.py"
CATALOG = "BASELINE_RULES.md"
MANIFEST = "RULE_PROVENANCE.json"
ORIGINAL_ID = "fixture-origin-rule"
ADAPTED_ID = "fixture-adapted-rule"
SOURCE_REVISION = "a1" * 20


class SipPolicyProvenanceTests(unittest.TestCase):
    def setUp(self) -> None:
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.package_root = self.root / "package"
        self.evidence_root = self.root / "evidence"
        self.package_root.mkdir()
        self.evidence_root.mkdir()
        self.original = {
            "id": ORIGINAL_ID,
            "origin": "original",
            "license": "MIT",
            "catalog": CATALOG,
            "features": ["exact-route-permission"],
        }
        self.document = {"schema_version": 1, "rules": [self.original]}
        self.write_catalog(ORIGINAL_ID)
        self.mit_text = (ROOT / "LICENSE").read_bytes()
        (self.package_root / "LICENSE").write_bytes(self.mit_text)

    def write_catalog(self, *ids: str) -> None:
        rows = "".join(f"| `{rule}` | Synthetic fixture |\n" for rule in ids)
        (self.package_root / CATALOG).write_text(
            "| ID | Basis |\n|---|---|\n" + rows, encoding="utf-8"
        )

    def write_asset(self, root: Path, name: str, content: bytes) -> dict[str, str]:
        destination = root / name
        destination.parent.mkdir(parents=True, exist_ok=True)
        destination.write_bytes(content)
        return {"path": name, "sha256": hashlib.sha256(content).hexdigest()}

    def write_manifest(self) -> None:
        (self.package_root / MANIFEST).write_text(
            json.dumps(self.document, indent=2) + "\n", encoding="utf-8"
        )

    def run_validator(self, *source_arguments: str) -> subprocess.CompletedProcess[str]:
        if not source_arguments:
            self.write_manifest()
            source_arguments = ("--package-root", str(self.package_root))
        return subprocess.run(
            [
                sys.executable,
                str(VALIDATOR),
                "--evidence-root",
                str(self.evidence_root),
                *source_arguments,
            ],
            capture_output=True,
            text=True,
            check=False,
            timeout=10,
        )

    def assert_accepted(self, *arguments: str) -> None:
        result = self.run_validator(*arguments)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def assert_rejected(self, diagnostic: str, *arguments: str) -> None:
        result = self.run_validator(*arguments)
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn(diagnostic.casefold(), (result.stdout + result.stderr).casefold())

    def test_independent_rule_is_accepted_as_original(self) -> None:
        self.assert_accepted()

    def test_altered_project_license_is_rejected(self) -> None:
        (self.package_root / "LICENSE").write_bytes(
            self.mit_text + b"Unexpected fixture terms\n"
        )
        self.assert_rejected("license")

    def test_catalog_and_manifest_must_declare_the_same_rule_ids(self) -> None:
        self.write_catalog(ORIGINAL_ID, "fixture-extra-catalog-rule")
        self.assert_rejected("catalog")

    def test_unknown_origin_and_unresolved_license_are_rejected(self) -> None:
        for field, value in [("origin", "unresolved"), ("license", "NOASSERTION")]:
            original = self.original[field]
            self.original[field] = value
            with self.subTest(field=field):
                self.assert_rejected(field)
            self.original[field] = original

    def add_adaptation(self, origin: str = "adapted") -> tuple[dict, dict]:
        upstream = self.write_asset(
            self.evidence_root,
            "upstream/fixture.json",
            b'{"purpose":"synthetic rule provenance"}\n',
        )
        upstream.update(
            {
                "id": "fixtures/benign-event",
                "url": f"https://source.example.invalid/fixtures/rules/blob/{SOURCE_REVISION}/fixture.json",
                "revision": SOURCE_REVISION,
            }
        )
        notice = self.write_asset(
            self.package_root, "notices/fixture-MIT.txt", self.mit_text
        )
        row = {
            "id": ADAPTED_ID,
            "origin": origin,
            "license": "MIT",
            "catalog": CATALOG,
            "features": ["decoded-user-agent-product"],
            "upstream": upstream,
            "notices": [notice],
        }
        self.write_qualification(row)
        self.document["rules"].append(row)
        self.write_catalog(ORIGINAL_ID, ADAPTED_ID)
        approval = provenance.ApprovedImport(
            origin=origin,
            license="MIT",
            revision=SOURCE_REVISION,
            sha256=upstream["sha256"],
            notice_sha256=(notice["sha256"],),
            features=frozenset(row["features"]),
        )
        return row, {(upstream["url"], upstream["id"]): approval}

    def write_qualification(self, row: dict, **changes: object) -> None:
        evidence = {
            "schema_version": 1,
            "rule_id": row["id"],
            "source_sha256": row["upstream"]["sha256"],
            "features": row["features"],
            "kind": "event-source-adaptation",
            "result": "passed",
            "oracle": "Synthetic benign event fixture",
            "verification": "Compared the fixture event to its expected observation.",
            **changes,
        }
        row["qualification"] = {
            "kind": evidence["kind"],
            **self.write_asset(
                self.evidence_root,
                "qualification/fixture.json",
                (json.dumps(evidence) + "\n").encode(),
            ),
        }

    def validate(self, approvals: dict) -> int:
        self.write_manifest()
        return provenance.validate_provenance(
            lambda name: (self.package_root / name).read_bytes(),
            self.evidence_root,
            approved_imports=approvals,
        )

    def test_permissive_adaptation_requires_reviewed_origin_and_retained_notice(
        self,
    ) -> None:
        _, approvals = self.add_adaptation()
        self.assertEqual(self.validate(approvals), 2)
        self.assert_rejected("approv")

    def test_unresolved_license_for_an_import_is_rejected(self) -> None:
        row, approvals = self.add_adaptation()
        row["license"] = "NOASSERTION"
        with self.assertRaisesRegex(provenance.ProvenanceError, r"(?i)license"):
            self.validate(approvals)

    def test_missing_notice_declaration_and_missing_notice_file_are_rejected(
        self,
    ) -> None:
        row, approvals = self.add_adaptation()
        notices = row.pop("notices")
        with self.assertRaisesRegex(provenance.ProvenanceError, r"(?i)notice"):
            self.validate(approvals)
        row["notices"] = notices
        (self.package_root / notices[0]["path"]).unlink()
        with self.assertRaisesRegex(provenance.ProvenanceError, r"(?i)notice"):
            self.validate(approvals)

    def test_changed_source_notice_and_qualification_digests_are_rejected(self) -> None:
        row, approvals = self.add_adaptation()
        for root, asset in [
            (self.evidence_root, row["upstream"]),
            (self.package_root, row["notices"][0]),
            (self.evidence_root, row["qualification"]),
        ]:
            path = root / asset["path"]
            original = path.read_bytes()
            path.write_bytes(original + b"changed fixture bytes\n")
            with self.subTest(path=asset["path"]):
                with self.assertRaisesRegex(
                    provenance.ProvenanceError, r"(?i)sha.?256|digest|hash"
                ):
                    self.validate(approvals)
            path.write_bytes(original)

    def test_updated_manifest_hash_cannot_substitute_for_the_approved_notice(
        self,
    ) -> None:
        row, approvals = self.add_adaptation()
        original = row["notices"][0]
        row["notices"] = [
            self.write_asset(
                self.package_root,
                original["path"],
                self.mit_text + b"New fixture terms\n",
            )
        ]
        with self.assertRaisesRegex(provenance.ProvenanceError, r"(?i)notice"):
            self.validate(approvals)

    def test_unknown_flow_state_semantics_are_rejected_even_with_pinned_evidence(
        self,
    ) -> None:
        row, approvals = self.add_adaptation()
        row["features"].append("unsupported-flow-state")
        self.write_qualification(row)
        with self.assertRaisesRegex(
            provenance.ProvenanceError, r"(?i)feature|semantics"
        ):
            self.validate(approvals)

    def test_import_cannot_claim_a_different_supported_capability(self) -> None:
        row, approvals = self.add_adaptation()
        row["features"] = ["exact-route-permission"]
        self.write_qualification(row)
        with self.assertRaisesRegex(
            provenance.ProvenanceError, r"(?i)feature|capabilit"
        ):
            self.validate(approvals)

    def test_mutable_source_revision_and_failed_review_are_rejected(self) -> None:
        row, approvals = self.add_adaptation()
        row["upstream"]["revision"] = "main"
        with self.assertRaisesRegex(provenance.ProvenanceError, r"(?i)revision|approv"):
            self.validate(approvals)
        row["upstream"]["revision"] = SOURCE_REVISION
        self.write_qualification(row, result="failed")
        with self.assertRaisesRegex(
            provenance.ProvenanceError, r"(?i)qualification|result"
        ):
            self.validate(approvals)

    def test_translation_cannot_use_adaptation_evidence_in_place_of_source_parity(
        self,
    ) -> None:
        _, approvals = self.add_adaptation(origin="translated")
        with self.assertRaisesRegex(
            provenance.ProvenanceError, r"(?i)parity|qualification"
        ):
            self.validate(approvals)

    def write_pack(
        self, rule_id: str, condition: str = "user_agent_product"
    ) -> dict[str, str]:
        return self.write_asset(
            self.package_root,
            "packs/fixture.json",
            json.dumps(
                {
                    "schema_version": 1,
                    "revision": 1,
                    "rules": [
                        {
                            "id": rule_id,
                            "stage": "ingress",
                            "condition": {
                                "type": condition,
                                "product": "FixtureObserver",
                            },
                        }
                    ],
                }
            ).encode(),
        )

    def write_archive(self) -> Path:
        self.write_manifest()
        destination = self.root / "rvoip-sip-policy-0.5.2.crate"
        with tarfile.open(destination, "w:gz") as archive:
            for path in sorted(self.package_root.rglob("*")):
                if not path.is_file():
                    continue
                name = path.relative_to(self.package_root).as_posix()
                data = path.read_bytes()
                member = tarfile.TarInfo(f"rvoip-sip-policy-0.5.2/{name}")
                member.size = len(data)
                archive.addfile(member, io.BytesIO(data))
        return destination

    def freeze_manifest(self) -> Path:
        self.write_manifest()
        approved = self.root / "approved-manifest.json"
        approved.write_bytes((self.package_root / MANIFEST).read_bytes())
        return approved

    def archive_arguments(self, approved: Path | None = None) -> tuple[str, ...]:
        expected = approved if approved is not None else self.freeze_manifest()
        return (
            "--archive",
            str(self.write_archive()),
            "--expected-manifest",
            str(expected),
        )

    def test_archive_rejects_even_consistent_replacement_manifest(self) -> None:
        expected = self.freeze_manifest()
        replacement = "fixture-replacement-rule"
        self.original["id"] = replacement
        self.write_catalog(replacement)
        self.assert_rejected("manifest", *self.archive_arguments(expected))

    def test_archive_retains_approved_manifest_and_rejects_unlisted_pack(self) -> None:
        self.assert_accepted(*self.archive_arguments())
        self.write_pack(ORIGINAL_ID)
        self.assert_rejected("pack", *self.archive_arguments())

    def test_declared_pack_matches_pinned_bytes_and_manifest_rule_ids(self) -> None:
        self.original["features"] = ["decoded-user-agent-product"]
        pack = self.write_pack(ORIGINAL_ID)
        self.document["packs"] = [
            {**pack, "rule_ids": [ORIGINAL_ID], "default_mode": "observe"}
        ]
        self.assert_accepted(*self.archive_arguments())
        changed_pack = self.write_pack("fixture-unreviewed-rule")
        self.assert_rejected("pack", *self.archive_arguments())
        self.document["packs"][0].update(changed_pack)
        self.assert_rejected("rule", *self.archive_arguments())

    def test_pinned_pack_rejects_unsupported_rule_condition_with_known_id(self) -> None:
        self.original["features"] = ["decoded-user-agent-product"]
        pack = self.write_pack(ORIGINAL_ID, condition="unsupported-flow-dependency")
        self.document["packs"] = [
            {**pack, "rule_ids": [ORIGINAL_ID], "default_mode": "observe"}
        ]
        self.assert_rejected("condition", *self.archive_arguments())
