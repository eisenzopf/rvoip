#!/usr/bin/env python3
"""Verify the SIP policy release manifest against local source and package bytes.

The package supplies the manifest, catalogs, notices, and optional pack payloads.
The evidence root supplies pinned upstream artifacts and qualification records.
Both checks run offline. Archive checks also compare the manifest to a trusted
copy from the checkout.
"""

from __future__ import annotations

import argparse
from collections.abc import Callable, Iterable, Mapping
from dataclasses import dataclass
import hashlib
import json
from pathlib import Path
import re
import sys
import tarfile
from urllib.parse import urlsplit


REPOSITORY = Path(__file__).resolve().parents[2]
PACKAGE = REPOSITORY / "crates/sip/sip-policy"
MANIFEST = "RULE_PROVENANCE.json"
MAX_ARTIFACT_BYTES = 4 * 1024 * 1024
RULE_ID = re.compile(r"[A-Za-z0-9][A-Za-z0-9._-]{0,63}\Z")
CATALOG_ROW = re.compile(
    r"^\|\s*`([A-Za-z0-9][A-Za-z0-9._-]{0,63})`\s*\|", re.MULTILINE
)
SHA256 = re.compile(r"[0-9a-f]{64}\Z")
GIT_REVISION = re.compile(r"[0-9a-f]{40}\Z")
SIP_TOKEN = re.compile(r"[A-Za-z0-9.\-!%*_+`'~]{1,128}\Z")
IMPORT_LICENSES = frozenset({"MIT", "BSD-3-Clause"})
QUALIFICATION_KINDS = {
    "adapted": "event-source-adaptation",
    "translated": "source-engine-parity",
}


class ProvenanceError(ValueError):
    """A source pin, qualification record, or packaged artifact is invalid."""


@dataclass(frozen=True)
class ApprovedImport:
    origin: str
    license: str
    revision: str
    sha256: str
    notice_sha256: tuple[str, ...]
    features: frozenset[str]


# These two scenario files and the complete upstream MIT notice were audited
# against the design's pinned source inventory. Each adaptation still needs
# its own source bytes, notice, and passing qualification record before shipping.
CROWDSEC_REVISION = "075c70f3ba722a4079de918cf8668c06aaa41ac7"
CROWDSEC_SCENARIOS = (
    f"https://raw.githubusercontent.com/crowdsecurity/hub/{CROWDSEC_REVISION}/"
    "scenarios/crowdsecurity"
)
CROWDSEC_NOTICE_SHA256 = (
    "388fce2152078f636fcade06400ca4e895c1eaad1f44e2c8e5eb2cf390a03467",
)
CROWDSEC_FAILURE_FEATURES = frozenset(
    {"verified-auth-failure-events", "bounded-leaky-bucket"}
)
FEATURES = CROWDSEC_FAILURE_FEATURES | {
    "decoded-user-agent-product",
    "initial-request-scope",
    "exact-route-permission",
    "distinct-target-window",
}
APPROVED_IMPORTS = {
    (
        f"{CROWDSEC_SCENARIOS}/asterisk_bf.yaml",
        "crowdsecurity/asterisk_bf",
    ): ApprovedImport(
        "adapted",
        "MIT",
        CROWDSEC_REVISION,
        "43bb0cfaf64bf6f4e2c3bcdb18d5791eae23443484838f79e8cb58d0d16b12a2",
        CROWDSEC_NOTICE_SHA256,
        CROWDSEC_FAILURE_FEATURES,
    ),
    (
        f"{CROWDSEC_SCENARIOS}/asterisk_user_enum.yaml",
        "crowdsecurity/asterisk_user_enum",
    ): ApprovedImport(
        "adapted",
        "MIT",
        CROWDSEC_REVISION,
        "34f8b68ab93046c9b1b746d0c5ecf6b749ef0eaef2ce15234a92e08c52bd01e0",
        CROWDSEC_NOTICE_SHA256,
        CROWDSEC_FAILURE_FEATURES | {"distinct-target-window"},
    ),
}

ReadArtifact = Callable[[str], bytes]


def fields(
    value: object, required: set[str], label: str, optional: set[str] | None = None
) -> dict:
    if not isinstance(value, dict):
        raise ProvenanceError(f"{label} must be an object")
    missing = required - value.keys()
    unexpected = value.keys() - required - (optional or set())
    if missing or unexpected:
        details = []
        if missing:
            details.append("missing " + ", ".join(sorted(missing)))
        if unexpected:
            details.append("unknown " + ", ".join(sorted(unexpected)))
        raise ProvenanceError(f"{label}: {'; '.join(details)}")
    return value


def nonempty(value: object, label: str) -> str:
    if not isinstance(value, str) or not value.strip():
        raise ProvenanceError(f"{label} must be a nonempty string")
    return value


def string_set(value: object, label: str, *, allow_empty: bool = False) -> set[str]:
    if not isinstance(value, list) or (not value and not allow_empty):
        raise ProvenanceError(
            f"{label} must be a {'possibly empty' if allow_empty else 'nonempty'} list"
        )
    parts = [nonempty(part, label) for part in value]
    if len(parts) != len(set(parts)):
        raise ProvenanceError(f"{label} contains duplicate values")
    return set(parts)


def object_pairs(pairs: list[tuple[str, object]]) -> dict:
    value = {}
    for key, item in pairs:
        if key in value:
            raise ProvenanceError(f"duplicate JSON field {key!r}")
        value[key] = item
    return value


def decode_json(data: bytes, label: str) -> object:
    try:
        return json.loads(data.decode("utf-8"), object_pairs_hook=object_pairs)
    except (UnicodeError, ValueError, RecursionError) as error:
        raise ProvenanceError(f"{label}: {error}") from error


def relative_path(value: object, label: str) -> str:
    path = nonempty(value, label)
    if (
        any(part in {"", ".", ".."} for part in path.split("/"))
        or "\\" in path
        or "\0" in path
    ):
        raise ProvenanceError(f"{label} must be a normalized relative path")
    return path


def read_data(read: ReadArtifact, path: str, label: str) -> bytes:
    try:
        data = read(path)
    except (OSError, ProvenanceError) as error:
        raise ProvenanceError(f"{label}: cannot read {path!r}: {error}") from error
    if len(data) > MAX_ARTIFACT_BYTES:
        raise ProvenanceError(f"{label}: {path!r} exceeds the artifact size bound")
    if not data:
        raise ProvenanceError(f"{label}: {path!r} is empty")
    return data


def check_pinned(read: ReadArtifact, path: object, digest: object, label: str) -> bytes:
    path = relative_path(path, f"{label} path")
    digest = nonempty(digest, f"{label} sha256")
    if not SHA256.fullmatch(digest):
        raise ProvenanceError(f"{label} requires a lowercase SHA-256 digest")
    data = read_data(read, path, label)
    if hashlib.sha256(data).hexdigest() != digest:
        raise ProvenanceError(f"{label}: SHA-256 mismatch for {path!r}")
    return data


def directory_reader(root: Path) -> ReadArtifact:
    root = root.resolve()

    def read(path: str) -> bytes:
        target = (root / path).resolve()
        if not target.is_relative_to(root) or not target.is_file():
            raise FileNotFoundError("expected a regular file inside the declared root")
        with target.open("rb") as stream:
            return stream.read(MAX_ARTIFACT_BYTES + 1)

    return read


def archive_reader(archive: tarfile.TarFile) -> tuple[ReadArtifact, tuple[str, ...]]:
    members = {}
    root = None
    for member in archive:
        name = relative_path(
            member.name.rstrip("/") if member.isdir() else member.name, "archive member"
        )
        prefix, _, path = name.partition("/")
        if root is None:
            root = prefix
        if prefix != root or not prefix.startswith("rvoip-sip-policy-"):
            raise ProvenanceError("archive must have one rvoip-sip-policy version root")
        if member.isdir():
            continue
        if not path or not member.isreg():
            raise ProvenanceError(
                f"archive member {name!r} must be a regular package file"
            )
        if path in members:
            raise ProvenanceError(f"duplicate archive entry {path!r}")
        members[path] = member

    def read(path: str) -> bytes:
        member = members.get(path)
        if member is None:
            raise FileNotFoundError("missing from archive")
        if member.size > MAX_ARTIFACT_BYTES:
            raise ProvenanceError("member exceeds the artifact size bound")
        stream = archive.extractfile(member)
        if stream is None:
            raise ProvenanceError("member has no regular file data")
        with stream:
            return stream.read(MAX_ARTIFACT_BYTES + 1)

    return read, tuple(path for path in members if path.startswith("packs/"))


def check_upstream_url(url: str, revision: str, digest: str, label: str) -> None:
    try:
        parsed = urlsplit(url)
    except ValueError as error:
        raise ProvenanceError(f"{label} has invalid upstream URL: {error}") from error
    if (
        parsed.scheme != "https"
        or not parsed.hostname
        or parsed.username is not None
        or parsed.password is not None
        or parsed.query
        or parsed.fragment
    ):
        raise ProvenanceError(f"{label} requires an HTTPS upstream artifact URL")
    commit = GIT_REVISION.fullmatch(revision) and revision in parsed.path.split("/")
    snapshot = SHA256.fullmatch(digest) and revision == f"sha256:{digest}"
    if not commit and not snapshot:
        raise ProvenanceError(
            f"{label} revision must be pinned in the URL or to the source digest"
        )


def check_import(
    rule: dict,
    features: set[str],
    read_package: ReadArtifact,
    read_evidence: ReadArtifact,
    approvals: Mapping[tuple[str, str], ApprovedImport],
) -> None:
    label = rule["id"]
    if rule["license"] not in IMPORT_LICENSES:
        raise ProvenanceError(f"{label} declares an unapproved import license")
    upstream = fields(
        rule["upstream"],
        {"id", "url", "revision", "path", "sha256"},
        f"{label} upstream",
    )
    upstream_id = nonempty(upstream["id"], f"{label} upstream ID")
    url = nonempty(upstream["url"], f"{label} upstream URL")
    revision = nonempty(upstream["revision"], f"{label} upstream revision")
    digest = nonempty(upstream["sha256"], f"{label} upstream sha256")
    check_upstream_url(url, revision, digest, label)

    approved = approvals.get((url, upstream_id))
    if approved is None:
        raise ProvenanceError(f"{label}: upstream artifact has no approved import")
    if (rule["origin"], rule["license"], revision, digest) != (
        approved.origin,
        approved.license,
        approved.revision,
        approved.sha256,
    ):
        raise ProvenanceError(
            f"{label}: origin, license, revision, or digest differs from the approved import"
        )
    if features != approved.features:
        raise ProvenanceError(f"{label}: features differ from the approved import")
    check_pinned(read_evidence, upstream["path"], digest, f"{label} upstream artifact")

    notices = rule["notices"]
    if not isinstance(notices, list) or not notices:
        raise ProvenanceError(f"{label} requires a nonempty packaged notices list")
    notice_digests = set()
    for entry in notices:
        notice = fields(entry, {"path", "sha256"}, f"{label} notice")
        check_pinned(read_package, notice["path"], notice["sha256"], f"{label} notice")
        notice_digests.add(notice["sha256"])
    if not approved.notice_sha256 or not set(approved.notice_sha256) <= notice_digests:
        raise ProvenanceError(f"{label} must retain every approved upstream notice")

    qualification = fields(
        rule["qualification"], {"kind", "path", "sha256"}, f"{label} qualification"
    )
    kind = QUALIFICATION_KINDS[rule["origin"]]
    if qualification["kind"] != kind:
        raise ProvenanceError(f"{label} requires {kind} qualification")
    data = check_pinned(
        read_evidence,
        qualification["path"],
        qualification["sha256"],
        f"{label} qualification",
    )
    evidence = fields(
        decode_json(data, f"{label} qualification"),
        {
            "schema_version",
            "rule_id",
            "source_sha256",
            "features",
            "kind",
            "result",
            "oracle",
            "verification",
        },
        f"{label} qualification evidence",
    )
    if (
        type(evidence["schema_version"]) is not int
        or evidence["schema_version"] != 1
        or evidence["rule_id"] != label
        or evidence["source_sha256"] != digest
        or evidence["kind"] != kind
        or evidence["result"] != "passed"
        or string_set(evidence["features"], f"{label} qualification features")
        != features
    ):
        raise ProvenanceError(
            f"{label} requires passing qualification for its exact source and features"
        )
    nonempty(evidence["oracle"], f"{label} qualification oracle")
    nonempty(evidence["verification"], f"{label} qualification verification")


def verify_catalogs(read: ReadArtifact, catalogs: Mapping[str, set[str]]) -> None:
    for path, ids in catalogs.items():
        text = read_data(read, path, "rule catalog").decode("utf-8")
        listed = CATALOG_ROW.findall(text)
        if len(listed) != len(set(listed)):
            raise ProvenanceError(f"{path}: duplicate catalog rule ID")
        if set(listed) != ids:
            difference = ", ".join(sorted(set(listed) ^ ids))
            raise ProvenanceError(
                f"{path}: catalog and manifest disagree on {difference}"
            )


def optional_rule(
    value: object, path: str, registered: Mapping[str, set[str]]
) -> tuple[str, int, str | None, str]:
    label = f"{path} optional rule"
    rule = fields(
        value,
        {"id", "stage", "condition"},
        label,
        optional={"priority", "scope", "action"},
    )
    rule_id = nonempty(rule["id"], f"{label} ID")
    label = f"{path} rule {rule_id}"
    if rule_id not in registered:
        raise ProvenanceError(f"{label}: unregistered rule ID")

    action = rule.get("action", "discard")
    condition = rule["condition"]
    kind = condition.get("type") if isinstance(condition, dict) else None
    if kind == "user_agent_product":
        fields(
            condition, {"type", "product"}, f"{label} condition", optional={"version"}
        )
        for key in ("product", "version"):
            if key not in condition:
                continue
            token = nonempty(condition[key], f"{label} {key}")
            if not SIP_TOKEN.fullmatch(token):
                raise ProvenanceError(f"{label}: invalid SIP {key} token")
        if (
            registered[rule_id] != {"decoded-user-agent-product"}
            or rule["stage"] != "ingress"
            or action not in ("continue", "discard")
        ):
            raise ProvenanceError(
                f"{label}: stage/action/features do not match User-Agent semantics"
            )
    else:
        raise ProvenanceError(
            f"{label}: unsupported optional observation condition {kind!r}"
        )

    listener = None
    if "scope" in rule:
        scope = rule["scope"]
        scope_type = scope.get("type") if isinstance(scope, dict) else None
        if scope_type == "listener":
            fields(scope, {"type", "listener_id"}, f"{label} scope")
            listener = nonempty(scope["listener_id"], f"{label} listener ID")
            if not RULE_ID.fullmatch(listener):
                raise ProvenanceError(f"{label}: invalid listener ID")
        elif scope_type == "any":
            fields(scope, {"type"}, f"{label} scope")
        else:
            raise ProvenanceError(f"{label}: unsupported scope {scope_type!r}")

    priority = rule.get("priority", 0)
    if type(priority) is not int or not 0 <= priority <= 1000:
        raise ProvenanceError(f"{label}: priority must be an integer from 0 to 1000")
    return rule_id, priority, listener, action


def verify_optional_packs(
    read: ReadArtifact,
    entries: object,
    pack_paths: Iterable[str],
    registered: Mapping[str, set[str]],
) -> None:
    if not isinstance(entries, list):
        raise ProvenanceError("manifest packs must be a list")
    declared = set()
    for value in entries:
        entry = fields(
            value, {"path", "sha256", "rule_ids", "default_mode"}, "optional pack"
        )
        path = relative_path(entry["path"], "optional pack path")
        if (
            not path.startswith("packs/")
            or not path.endswith(".json")
            or path in declared
        ):
            raise ProvenanceError(f"invalid or duplicate optional pack path {path!r}")
        declared.add(path)
        if entry["default_mode"] != "observe":
            raise ProvenanceError(f"{path}: optional policies must default to observe")
        expected = string_set(entry["rule_ids"], f"{path} rule IDs", allow_empty=True)
        if not expected <= registered.keys():
            raise ProvenanceError(f"{path}: unregistered rule IDs")
        data = check_pinned(read, path, entry["sha256"], "optional pack")
        if len(data) > 65_536:
            raise ProvenanceError(f"{path}: exceeds the 65536-byte policy pack bound")
        pack = fields(
            decode_json(data, path), {"schema_version", "revision", "rules"}, path
        )
        if type(pack["schema_version"]) is not int or pack["schema_version"] != 1:
            raise ProvenanceError(f"{path}: unsupported policy pack schema")
        revision = pack["revision"]
        if type(revision) is not int or not 0 <= revision < 2**64:
            raise ProvenanceError(
                f"{path}: revision must be an unsigned 64-bit integer"
            )
        if not isinstance(pack["rules"], list) or len(pack["rules"]) > 128:
            raise ProvenanceError(
                f"{path}: rules must be a list of at most 128 entries"
            )
        rules = [optional_rule(rule, path, registered) for rule in pack["rules"]]
        actual = [rule_id for rule_id, *_ in rules]
        for index, (left_id, priority, listener, action) in enumerate(rules):
            for right_id, right_priority, right_listener, right_action in rules[
                index + 1 :
            ]:
                scopes_overlap = (
                    listener is None
                    or right_listener is None
                    or listener == right_listener
                )
                if (
                    scopes_overlap
                    and priority == right_priority
                    and action != right_action
                ):
                    raise ProvenanceError(
                        f"{path}: conflicting optional rules {left_id} and {right_id}"
                    )
        if string_set(actual, f"{path} payload rule IDs", allow_empty=True) != expected:
            raise ProvenanceError(f"{path}: payload and manifest rule IDs differ")
    if extra := set(pack_paths) - declared:
        raise ProvenanceError(
            "unregistered optional pack payloads: " + ", ".join(sorted(extra))
        )


def validate_provenance(
    read_package: ReadArtifact,
    evidence_root: Path,
    approved_imports: Mapping[tuple[str, str], ApprovedImport] = APPROVED_IMPORTS,
    pack_paths: Iterable[str] = (),
) -> int:
    read_evidence = directory_reader(evidence_root)
    manifest = fields(
        decode_json(read_data(read_package, MANIFEST, "rule manifest"), MANIFEST),
        {"schema_version", "rules"},
        "manifest",
        optional={"packs"},
    )
    if type(manifest["schema_version"]) is not int or manifest["schema_version"] != 1:
        raise ProvenanceError("unsupported provenance schema_version")
    if not isinstance(manifest["rules"], list) or not manifest["rules"]:
        raise ProvenanceError("manifest rules must be a nonempty list")
    project_license = read_data(
        directory_reader(REPOSITORY), "LICENSE", "project license"
    )
    if read_data(read_package, "LICENSE", "original rule license") != project_license:
        raise ProvenanceError(
            "the packaged LICENSE differs from the original project MIT grant"
        )

    registered: dict[str, set[str]] = {}
    catalogs: dict[str, set[str]] = {}
    for index, value in enumerate(manifest["rules"]):
        label = f"manifest rule {index + 1}"
        if not isinstance(value, dict):
            raise ProvenanceError(f"{label} must be an object")
        origin = nonempty(value.get("origin"), f"{label} origin")
        required = {"id", "origin", "license", "catalog", "features"}
        if origin in QUALIFICATION_KINDS:
            required |= {"upstream", "notices", "qualification"}
        elif origin != "original":
            raise ProvenanceError(f"{label} has unknown origin {origin!r}")
        rule = fields(value, required, label)
        rule_id = nonempty(rule["id"], f"{label} ID")
        nonempty(rule["license"], f"{rule_id} license")
        if not RULE_ID.fullmatch(rule_id) or rule_id in registered:
            raise ProvenanceError(f"invalid or duplicate rule ID {rule_id!r}")
        catalog = relative_path(rule["catalog"], f"{rule_id} catalog")
        catalogs.setdefault(catalog, set()).add(rule_id)
        features = string_set(rule["features"], f"{rule_id} features")
        registered[rule_id] = features
        if unsupported := features - FEATURES:
            raise ProvenanceError(
                f"{rule_id} requires unsupported features: {', '.join(sorted(unsupported))}"
            )

        if origin == "original":
            if rule["license"] != "MIT":
                raise ProvenanceError(
                    f"{rule_id}: original rules must use the project's MIT license"
                )
        else:
            check_import(rule, features, read_package, read_evidence, approved_imports)

    verify_catalogs(read_package, catalogs)
    verify_optional_packs(
        read_package, manifest.get("packs", []), pack_paths, registered
    )
    return len(registered)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    source = parser.add_mutually_exclusive_group()
    source.add_argument("--package-root", type=Path, default=PACKAGE)
    source.add_argument(
        "--archive", type=Path, help="validate a Cargo .crate without extracting it"
    )
    parser.add_argument("--evidence-root", type=Path, default=REPOSITORY)
    parser.add_argument(
        "--expected-manifest", type=Path, help="trusted manifest for an archive"
    )
    args = parser.parse_args()
    if args.expected_manifest and not args.archive:
        parser.error("--expected-manifest requires --archive")

    try:
        if args.archive:
            with tarfile.open(args.archive, "r:gz") as archive:
                read_package, pack_paths = archive_reader(archive)
                manifest = args.expected_manifest or PACKAGE / MANIFEST
                expected = read_data(
                    directory_reader(manifest.parent),
                    manifest.name,
                    "expected manifest",
                )
                packaged = read_data(read_package, MANIFEST, "archive manifest")
                if packaged != expected:
                    raise ProvenanceError(
                        "archive manifest differs from the trusted manifest"
                    )
                count = validate_provenance(
                    read_package, args.evidence_root, pack_paths=pack_paths
                )
        else:
            read_package = directory_reader(args.package_root)
            pack_paths = (
                path.relative_to(args.package_root).as_posix()
                for path in (args.package_root / "packs").rglob("*")
                if not path.is_dir()
            )
            count = validate_provenance(
                read_package, args.evidence_root, pack_paths=pack_paths
            )
    except (OSError, UnicodeError, tarfile.TarError, ProvenanceError) as error:
        print(f"SIP policy provenance: {error}", file=sys.stderr)
        return 1
    print(f"Validated provenance for {count} SIP policy rules.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
