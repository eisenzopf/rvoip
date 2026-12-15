#!/usr/bin/env python3
"""Prepare, verify, audit, and publish one version of the rvoip workspace."""

from __future__ import annotations

import argparse
import collections
import concurrent.futures
import datetime as dt
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import shutil
import tempfile
import threading
import time
import tomllib
from typing import Any
import urllib.error
import urllib.request


EXPECTED_PACKAGE_COUNT = 50
EXPECTED_PACKAGE_COUNT_LINE = re.compile(r"^EXPECTED_PACKAGE_COUNT = ([0-9]+)$", re.M)
RELEASE_LOCK_MANIFESTS = (Path("Cargo.toml"), Path("examples/Cargo.toml"))
SEMVER = re.compile(r"^[0-9]+\.[0-9]+\.[0-9]+$")
COMMIT_SHA = re.compile(r"^[0-9a-f]{40}$")
USER_AGENT = "rvoip-unified-release/1.0"
DEFAULT_POLL_SECONDS = 15
DEFAULT_TIMEOUT_SECONDS = 900
# Crates uploaded at once within one topological level. crates.io throttles
# bursts of new versions with HTTP 429; uploads back off and retry.
DEFAULT_PUBLISH_JOBS = 4
PUBLISH_RETRY_ATTEMPTS = 6
RATE_LIMIT_MARKERS = ("429", "too many requests", "rate limit", "published too many")
PACKAGE_MANIFEST_SCHEMA = "rvoip-release-packages-v1"
PACKAGE_MANIFEST_NAME = "release-packages.json"
SIP_POLICY_PACKAGE = "rvoip-sip-policy"
# Files whose rvoip version references preparation rewrites. A file that
# mentions an unrelated version string that could equal a release (the vCon
# wire format's `vcon: "0.4.0"`, for example) must not be listed: preparation
# rewrites every occurrence of the workspace version in a file that does not
# yet name the target.
ACTIVE_RELEASE_METADATA_FILES = (
    Path("README.md"),
    Path("crates/rvoip/README.md"),
    Path("crates/foundation/rvoip-core/README.md"),
    Path("crates/foundation/rvoip-core-traits/README.md"),
    Path("crates/foundation/infra-common/README.md"),
    Path("crates/identity/auth-core/README.md"),
    Path("crates/identity/users-core/README.md"),
    Path("crates/media/codec-core/README.md"),
    Path("crates/media/rtp-core/README.md"),
    Path("crates/media/rtp-core/TODO.md"),
    Path("crates/media/rtp-core/examples/README.md"),
    Path("crates/media/rtp-core/examples/TODO.md"),
    Path("crates/media/rtp-core/src/api/SRTP_TRANSPORT_FIX.md"),
    Path("crates/media/rtp-core/src/api/TODO.md"),
    Path("crates/media/rvoip-audio-send-queue/README.md"),
    Path("crates/moq/rvoip-moq-relay/README.md"),
    Path("crates/sip/rvoip-sip/README.md"),
    Path("crates/sip/rvoip-sip/docs/BETA_RELEASE_CHECKLIST.md"),
    Path("crates/sip/rvoip-sip/docs/INTEROP_CI_PLAN.md"),
    Path("docs/release/RELEASE_NOTES_NEXT.md"),
    Path("crates/sip/rvoip-sip/docs/TOPOLOGY_PROFILES.md"),
    Path("crates/sip/sip-core/DEVELOPER_GUIDE.md"),
    Path("crates/sip/sip-core/README.md"),
    Path("crates/sip/sip-proxy/README.md"),
    Path("crates/sip/sip-transport/README.md"),
    Path("docs/PRODUCTION_HARDENING_ROADMAP.md"),
    Path("docs/FEATURE_BUNDLES.md"),
    Path("examples/README.md"),
    Path("examples/01-quickstart-p2p/Cargo.toml"),
    Path("examples/02-softphone-audio/Cargo.toml"),
    Path("examples/03-register-to-pbx/Cargo.toml"),
    Path("examples/04-call-control/Cargo.toml"),
    Path("examples/05-blind-transfer/Cargo.toml"),
    Path("examples/06-attended-transfer/Cargo.toml"),
    Path("examples/07-secure-call-srtp/Cargo.toml"),
    Path("examples/08-tls-transport/Cargo.toml"),
    Path("examples/09-ivr-server/Cargo.toml"),
    Path("examples/10-call-center-b2bua/Cargo.toml"),
    Path("examples/11-ai-harness-demo/Cargo.toml"),
    Path("examples/12-customer-escalation-sip-webrtc/Cargo.toml"),
    Path("examples/13-sip-to-amazon-connect/Cargo.toml"),
    Path("examples/14-vapi-agent/Cargo.toml"),
    Path("examples/15-sip-policy/Cargo.toml"),
    Path("crates/sip/rvoip-sip/scripts/full_beta_release.sh"),
    Path("crates/sip/sip-dialog/README.md"),
    Path("crates/sip/sip-registrar/README.md"),
    Path("crates/tools/rvoip-testkit/README.md"),
)
# These locations are immutable release history and are deliberately excluded
# from version preparation. A current policy/status document must be listed in
# ACTIVE_RELEASE_METADATA_FILES instead of being placed under one of these.
HISTORICAL_RELEASE_METADATA_PREFIXES = (
    Path("crates/sip/rvoip-sip/docs/releases"),
    Path("docs/RELEASE_0_3_9_PLAN.md"),
    Path("docs/RELEASE_0_3_9_THELVE_ASSESSMENT.md"),
    Path("crates/uctp/rvoip-uctp/UCTP_IMPLEMENTATION_PLAN.md"),
)
# A migration guide named for a release (MIGRATING_0.4.md, MIGRATION_0.3.5.md,
# MIGRATION-0.2.md) pins its dependency snippets to that release by design.
VERSIONED_MIGRATION_GUIDE = re.compile(
    r"^MIGRAT(?:ING|ION)[-_][0-9]+(?:[._][0-9]+){1,2}\.md$"
)
# An rvoip dependency line in a manifest or a documentation snippet: a bare
# `rvoip` / `rvoip-*` key or a key renamed with `package = "rvoip-*"`, with a
# plain or table version requirement. The line may sit in a Rust doc comment,
# a TOML or shell comment, or a Markdown quote. Partial (`"0.3"`) and
# operator-prefixed (`"=0.3.12"`) requirements are captured so that they can
# be rejected: every live snippet must name the exact workspace version.
_DEPENDENCY_REQUIREMENT = r'[=^~]?[0-9]+(?:\.[0-9]+){0,2}'
DEPENDENCY_EXAMPLE_VERSION = re.compile(
    r'(?m)^[ \t]*(?:(?://[/!]?|#|>|\*)[ \t]*)?'
    r'(?:rvoip(?:-[A-Za-z0-9_-]+)?[ \t]*=[ \t]*'
    rf'(?:"(?P<plain>{_DEPENDENCY_REQUIREMENT})"|'
    rf'\{{[^\n}}]*\bversion[ \t]*=[ \t]*"(?P<table>{_DEPENDENCY_REQUIREMENT})"[^\n}}]*\}})'
    r'|[A-Za-z0-9_-]+[ \t]*=[ \t]*\{'
    r'(?=[^\n}]*\bpackage[ \t]*=[ \t]*"rvoip(?:-[A-Za-z0-9_-]+)?")'
    rf'[^\n}}]*\bversion[ \t]*=[ \t]*"(?P<renamed>{_DEPENDENCY_REQUIREMENT})"[^\n}}]*\}})'
)
# Phrases that bind a version to release evidence or history: what a
# published release recorded, or when a behaviour arrived. Prepare's
# all-marker update leaves these lines alone, so a version bump never
# relabels the published release's qualification as the next one's
# (the 0.5.0 bump relabelled 15 such lines, restored by hand in 2ae9fa49c).
# `{version}` is the escaped workspace version being replaced.
RELEASE_EVIDENCE_LINE_PATTERNS = (
    r"\b(?:after|since)\s+`?{version}`?",
    r"\b(?:new|introduced|added|mandatory)\s+in\s+`?{version}`?",
    r"\bpublished\s+`?v?{version}`?",
    r"`?{version}`?\s+(?:release\s+evidence|performance\s+evaluation)",
    r"\bprotected\s+`?{version}`?\s+qualification",
    r"`?{version}`?\s+is\s+(?:also\s+)?the\s+first\s+release",
    r"\btag\s+`v{version}`",
    r"/releases/tag/v{version}\b",
    r"\bqualified\s+runtime\s+crate\s+version:\s*`{version}`",
)
CURRENT_WORKSPACE_RELEASE_VERSION = re.compile(
    r"(?m)^(?P<prefix>Current workspace runtime crate version:\s*`)"
    r"[0-9]+\.[0-9]+\.[0-9]+(?P<suffix>`\.)$"
)
LIVE_DEPENDENCY_SCAN_SUFFIXES = frozenset({".md", ".rs", ".toml"})
LIVE_DEPENDENCY_SCAN_IGNORED_DIRS = frozenset({".git", "node_modules", "target"})
VERIFICATION_RECEIPT_SCHEMA = "rvoip-unified-release-verification-v4"
REMOTE_QUALIFICATION_SCHEMA = "rvoip-release-qualification-v1"
# Qualification profiles a release may be published from. `remote-release` is
# the nightly profile; the release profiles add the release-only RFC 7502
# benchmark gate (docs/release/BENCH_GATE_INTERFACE.md).
RELEASE_QUALIFICATION_PROFILES = ("remote-release", "release-patch", "release-minor")
# Feature releases retain full benchmark qualification. Patch releases may
# explicitly select release-patch-smoke; its evidence discloses omitted gates.
BENCH_REQUIRED_FROM = (0, 5, 0)
REMOTE_GATE_CATALOG_SCHEMA = "rvoip-release-gate-catalog-v1"
REMOTE_REPORT_SUMMARY_SCHEMA = "rvoip-release-qualification-summary-v1"
TARGETED_DELTA_ATTESTATION_SCHEMA = "rvoip-targeted-delta-attestation-v1"
TARGETED_POSTGRES_EVIDENCE_SCHEMA = "rvoip-vcon-postgres-live-evidence-v1"
CARRY_FORWARD_ATTESTATION_SCHEMA = "rvoip-release-carry-forward-attestation-v1"
VCON_SCHEMA_COMMIT = "2342aba64bdb71d9e80ab6e274a3921e2b1c769e"
TARGETED_DELTA_VERSION = "0.3.3"
TARGETED_DELTA_BASE_TAG = "v0.3.2"
TARGETED_DELTA_EXACT_PATHS = frozenset(
    {
        "Cargo.toml",
        "Cargo.lock",
        "README.md",
        "CHANGELOG.md",
        "docs/RELEASING.md",
        "docs/PRD.md",
        "docs/CONVERSATION_PROTOCOL.md",
        "docs/INTERFACE_DESIGN.md",
        "docs/GAP_PLAN.md",
        ".github/workflows/vcon.yml",
        "scripts/release.py",
        "scripts/release.sh",
        "scripts/test_release.py",
        "crates/sip/rvoip-sip/Cargo.toml",
        "crates/webrtc/rvoip-webrtc-stack/Cargo.toml",
        "crates/foundation/rvoip-core/Cargo.toml",
        "crates/foundation/rvoip-core/README.md",
        "crates/foundation/rvoip-core/src/events.rs",
        "crates/foundation/rvoip-core/src/lib.rs",
        "crates/foundation/rvoip-core/src/orchestrator.rs",
        "crates/foundation/rvoip-core/src/vcon.rs",
        "crates/foundation/rvoip-core/src/store/vcon_store.rs",
        "crates/foundation/rvoip-core/tests/vcon_emission.rs",
        "crates/rvoip/README.md",
        "crates/rvoip/src/lib.rs",
        "examples/README.md",
        "crates/uctp/rvoip-quic/Cargo.toml",
        "crates/uctp/rvoip-quic/tests/e2e_full_stack.rs",
        "crates/uctp/rvoip-uctp/UCTP_IMPLEMENTATION_PLAN.md",
    }
)
TARGETED_DELTA_PATH_PREFIXES = (
    "crates/extensions/rvoip-vcon/",
    "crates/extensions/rvoip-vcon-postgres/",
    "examples/11-ai-harness-demo/",
)

TARGETED_DELTA_COMMANDS: tuple[tuple[str, tuple[str, ...]], ...] = (
    (
        "vcon-all-targets",
        ("cargo", "test", "-p", "rvoip-vcon", "--all-targets", "--locked"),
    ),
    (
        "core-vcon-lib",
        ("cargo", "test", "-p", "rvoip-core", "--lib", "vcon", "--locked"),
    ),
    (
        "core-vcon-emission",
        (
            "cargo",
            "test",
            "-p",
            "rvoip-core",
            "--test",
            "vcon_emission",
            "--locked",
        ),
    ),
    (
        "core-no-default-features",
        (
            "cargo",
            "check",
            "-p",
            "rvoip-core",
            "--no-default-features",
            "--all-targets",
            "--locked",
        ),
    ),
    (
        "core-all-features",
        (
            "cargo",
            "check",
            "-p",
            "rvoip-core",
            "--all-features",
            "--all-targets",
            "--locked",
        ),
    ),
    (
        "quic-e2e-full-stack",
        (
            "cargo",
            "test",
            "-p",
            "rvoip-quic",
            "--test",
            "e2e_full_stack",
            "--locked",
        ),
    ),
    (
        "facade-voip-3",
        ("cargo", "check", "-p", "rvoip", "--features", "voip-3", "--locked"),
    ),
    (
        "ai-harness-example",
        (
            "cargo",
            "check",
            "--manifest-path",
            "examples/11-ai-harness-demo/Cargo.toml",
        ),
    ),
    (
        "release-unit-tests",
        ("python3", "-m", "unittest", "scripts/test_release.py"),
    ),
)
TARGETED_POSTGRES_COMMAND = (
    "cargo",
    "test",
    "-p",
    "rvoip-vcon-postgres",
    "--all-targets",
    "--features",
    "core-store,live-tests",
    "--locked",
)


class ReleaseError(RuntimeError):
    """A fail-closed release validation error."""


def repository_root() -> Path:
    return Path(__file__).resolve().parent.parent


def utc_now() -> str:
    return dt.datetime.now(dt.timezone.utc).replace(microsecond=0).isoformat()


def run(
    argv: list[str],
    *,
    cwd: Path,
    check: bool = True,
    capture: bool = True,
    env: dict[str, str] | None = None,
) -> subprocess.CompletedProcess[str]:
    completed = subprocess.run(
        argv,
        cwd=cwd,
        check=False,
        text=True,
        capture_output=capture,
        env=env,
    )
    if check and completed.returncode:
        detail = (completed.stdout or "") + (completed.stderr or "")
        raise ReleaseError(
            f"command failed ({completed.returncode}): {' '.join(argv)}\n{detail.strip()}"
        )
    return completed


def git_output(root: Path, *args: str) -> str:
    return run(["git", *args], cwd=root).stdout.strip()


def ensure_clean(root: Path) -> None:
    status = git_output(root, "status", "--porcelain")
    if status:
        raise ReleaseError(f"working tree must be clean:\n{status}")


def ensure_release_state(
    root: Path,
    version: str,
    *,
    require_no_tag: bool,
    qualified_head: str | None = None,
) -> str:
    ensure_clean(root)
    branch = git_output(root, "branch", "--show-current")
    if branch != "main":
        raise ReleaseError(f"release commands require branch main, found {branch!r}")
    head = git_output(root, "rev-parse", "HEAD")
    if qualified_head is not None:
        if not COMMIT_SHA.fullmatch(qualified_head):
            raise ReleaseError("qualified release HEAD must be a full commit SHA")
        if qualified_head != head:
            raise ReleaseError("qualified release HEAD does not match the checkout")
    remote = run(
        ["git", "ls-remote", "origin", "refs/heads/main"], cwd=root
    ).stdout.split()
    if not remote:
        raise ReleaseError("current origin/main could not be resolved")
    remote_head = remote[0]
    if remote_head != head and qualified_head != head:
        raise ReleaseError("HEAD must exactly match the current origin/main")
    if remote_head != head:
        run(["git", "fetch", "--no-tags", "origin", remote_head], cwd=root)
        ancestor = run(
            ["git", "merge-base", "--is-ancestor", head, remote_head],
            cwd=root,
            check=False,
        )
        if ancestor.returncode:
            raise ReleaseError(
                "qualified release HEAD must be an ancestor of current origin/main"
            )
    tag = f"v{version}"
    if require_no_tag:
        local_tag = run(
            ["git", "show-ref", "--verify", "--quiet", f"refs/tags/{tag}"],
            cwd=root,
            check=False,
        )
        remote_tag = run(
            ["git", "ls-remote", "--tags", "origin", f"refs/tags/{tag}"],
            cwd=root,
        ).stdout.strip()
        if local_tag.returncode == 0 or remote_tag:
            raise ReleaseError(f"release tag {tag} already exists")
    return head


def cargo_metadata(root: Path, *, locked: bool) -> dict[str, Any]:
    argv = ["cargo", "metadata", "--no-deps", "--format-version", "1"]
    if locked:
        argv.append("--locked")
    return json.loads(run(argv, cwd=root).stdout)


def release_lock_paths(root: Path) -> tuple[Path, ...]:
    return tuple(root / manifest.parent / "Cargo.lock" for manifest in RELEASE_LOCK_MANIFESTS)


def refresh_release_lockfiles(root: Path) -> None:
    for manifest in RELEASE_LOCK_MANIFESTS:
        manifest_path = root / manifest
        if not manifest_path.is_file():
            raise ReleaseError(f"release lock manifest is missing: {manifest}")
        run(
            [
                "cargo",
                "metadata",
                "--manifest-path",
                str(manifest),
                "--format-version",
                "1",
            ],
            cwd=root,
        )


def validate_release_lockfiles(root: Path) -> None:
    for manifest in RELEASE_LOCK_MANIFESTS:
        run(
            [
                "cargo",
                "metadata",
                "--manifest-path",
                str(manifest),
                "--format-version",
                "1",
                "--locked",
            ],
            cwd=root,
        )


def publishable_packages(metadata: dict[str, Any]) -> dict[str, dict[str, Any]]:
    members = set(metadata["workspace_members"])
    packages: dict[str, dict[str, Any]] = {}
    for package in metadata["packages"]:
        if package["id"] not in members or package.get("publish") == []:
            continue
        name = package["name"]
        if name in packages:
            raise ReleaseError(f"duplicate workspace package name: {name}")
        packages[name] = package
    return packages


def internal_dependencies(
    package: dict[str, Any], package_names: set[str]
) -> set[str]:
    return {
        dependency["name"]
        for dependency in package["dependencies"]
        if dependency["name"] in package_names
        and (
            dependency.get("kind") != "dev"
            or dependency.get("req", "*") != "*"
        )
    }


def topological_order(packages: dict[str, dict[str, Any]]) -> list[str]:
    names = set(packages)
    indegree = {name: 0 for name in names}
    dependents: dict[str, list[str]] = {name: [] for name in names}
    for name, package in packages.items():
        for dependency in internal_dependencies(package, names):
            dependents[dependency].append(name)
            indegree[name] += 1
    ready = collections.deque(sorted(name for name, degree in indegree.items() if degree == 0))
    ordered: list[str] = []
    while ready:
        name = ready.popleft()
        ordered.append(name)
        for dependent in sorted(dependents[name]):
            indegree[dependent] -= 1
            if indegree[dependent] == 0:
                ready.append(dependent)
    if len(ordered) != len(packages):
        cycle = sorted(name for name, degree in indegree.items() if degree)
        raise ReleaseError(f"publishable workspace dependency cycle: {cycle}")
    return ordered


def topological_levels(packages: dict[str, dict[str, Any]]) -> list[list[str]]:
    """Group packages so each level depends only on earlier levels."""

    names = set(packages)
    dependencies = {
        name: internal_dependencies(package, names) for name, package in packages.items()
    }
    levels: list[list[str]] = []
    placed: set[str] = set()
    while len(placed) < len(names):
        level = sorted(name for name in names - placed if dependencies[name] <= placed)
        if not level:
            cycle = sorted(names - placed)
            raise ReleaseError(f"publishable workspace dependency cycle: {cycle}")
        levels.append(level)
        placed.update(level)
    return levels


def require_version(value: str) -> str:
    if not SEMVER.fullmatch(value):
        raise ReleaseError(f"version must be stable X.Y.Z SemVer, got {value!r}")
    return value


def version_tuple(value: str) -> tuple[int, int, int]:
    require_version(value)
    return tuple(int(part) for part in value.split("."))  # type: ignore[return-value]


def replace_section_version(text: str, section: str, replacement: str) -> str:
    lines = text.splitlines(keepends=True)
    active = False
    found = 0
    for index, line in enumerate(lines):
        stripped = line.strip()
        if stripped == f"[{section}]":
            active = True
            continue
        if active and stripped.startswith("["):
            active = False
        if active and re.match(r"^version(?:\.workspace)?\s*=", stripped):
            newline = "\n" if line.endswith("\n") else ""
            indent = line[: len(line) - len(line.lstrip())]
            lines[index] = f"{indent}{replacement}{newline}"
            found += 1
    if found != 1:
        raise ReleaseError(f"expected one version key in [{section}], found {found}")
    return "".join(lines)


def update_workspace_dependency_versions(
    text: str, package_names: set[str], version: str
) -> str:
    lines = text.splitlines(keepends=True)
    active = False
    seen: set[str] = set()
    for index, line in enumerate(lines):
        stripped = line.strip()
        if stripped == "[workspace.dependencies]":
            active = True
            continue
        if active and stripped.startswith("["):
            active = False
        if not active or "=" not in line:
            continue
        name = line.split("=", 1)[0].strip()
        package_match = re.search(r'\bpackage\s*=\s*"([^"]+)"', line)
        package_name = package_match.group(1) if package_match else name
        if package_name not in package_names:
            continue
        pattern = re.compile(r'(version\s*=\s*")[^"]+(")')
        if not pattern.search(line):
            raise ReleaseError(
                "internal workspace dependency "
                f"{name}->{package_name} lacks a registry version"
            )
        lines[index] = pattern.sub(rf"\g<1>{version}\g<2>", line, count=1)
        seen.add(name)
    if not seen:
        raise ReleaseError("no internal workspace dependency versions were updated")
    return "".join(lines)


def update_member_dependency_versions(
    text: str, dependency_names: set[str], version: str
) -> str:
    lines = text.splitlines(keepends=True)
    dependency_section = re.compile(
        r"^\[(?:target\..+\.)?"
        r"(?:dependencies|dev-dependencies|build-dependencies)\]$"
    )
    dependency_table = re.compile(
        r"^\[(?:target\..+\.)?"
        r"(?:dependencies|dev-dependencies|build-dependencies)"
        r"\.([A-Za-z0-9_-]+)\]$"
    )
    active_section = False
    active_dependency: str | None = None
    version_field = re.compile(r'(version\s*=\s*")[^"]+(")')
    table_version = re.compile(r'^(\s*version\s*=\s*")[^"]+(")')
    simple_version = re.compile(
        r'^(\s*[A-Za-z0-9_-]+\s*=\s*")[^"]+(")'
    )

    for index, line in enumerate(lines):
        stripped = line.strip()
        if stripped.startswith("["):
            table_match = dependency_table.fullmatch(stripped)
            active_dependency = (
                table_match.group(1)
                if table_match and table_match.group(1) in dependency_names
                else None
            )
            active_section = dependency_section.fullmatch(stripped) is not None
            continue
        if active_dependency is not None:
            if table_version.search(line):
                lines[index] = table_version.sub(
                    rf"\g<1>{version}\g<2>", line, count=1
                )
            continue
        if not active_section or "=" not in line:
            continue
        name = line.split("=", 1)[0].strip()
        if name not in dependency_names:
            continue
        if version_field.search(line):
            lines[index] = version_field.sub(
                rf"\g<1>{version}\g<2>", line, count=1
            )
        elif simple_version.search(line):
            lines[index] = simple_version.sub(
                rf"\g<1>{version}\g<2>", line, count=1
            )
    return "".join(lines)


def validate_member_dependency_versions(
    packages: dict[str, dict[str, Any]], version: str
) -> None:
    expected_requirement = f"^{version}"
    wrong: set[str] = set()
    for package_name, package in packages.items():
        for dependency in package.get("dependencies", []):
            dependency_name = dependency.get("name")
            if dependency_name not in packages:
                continue
            requirement = dependency.get("req")
            if requirement == expected_requirement or (
                dependency.get("kind") == "dev" and requirement == "*"
            ):
                continue
            declared_name = dependency.get("rename") or dependency_name
            target = (
                f"{declared_name} ({dependency_name})"
                if declared_name != dependency_name
                else str(dependency_name)
            )
            wrong.add(f"{package_name} -> {target}@{requirement}")
    if wrong:
        raise ReleaseError(
            f"member internal requirements are not {version}: {sorted(wrong)}"
        )


def planned_version_edits(
    root: Path, packages: dict[str, dict[str, Any]], version: str
) -> dict[Path, bytes]:
    root_manifest = root / "Cargo.toml"
    root_text = root_manifest.read_text()
    root_text = replace_section_version(
        root_text, "workspace.package", f'version = "{version}"'
    )
    root_text = update_workspace_dependency_versions(
        root_text, set(packages), version
    )
    changes: dict[Path, bytes] = {root_manifest: root_text.encode()}
    for package in packages.values():
        manifest = Path(package["manifest_path"])
        text = manifest.read_text()
        updated = replace_section_version(
            text, "package", "version.workspace = true"
        )
        internal_dependency_names = {
            dependency.get("rename") or dependency.get("name")
            for dependency in package.get("dependencies", [])
            if dependency.get("name") in packages
        }
        updated = update_member_dependency_versions(
            updated, internal_dependency_names, version
        )
        changes[manifest] = updated.encode()
    return changes


def planned_release_metadata_edits(
    root: Path, current_version: str, version: str
) -> dict[Path, bytes]:
    """Update active release references without rewriting historical evidence.

    Candidate-aware documents can intentionally mention both the published
    version and the next version.  In those files, only live dependency
    examples are mechanical release metadata; the remaining version prose is
    author-owned history or qualification context.  Documents that do not yet
    mention the target get the all-marker update, except on lines that cite
    the version as release evidence or history
    (`RELEASE_EVIDENCE_LINE_PATTERNS`).
    """
    validate_active_release_metadata(root, current_version)
    changes: dict[Path, bytes] = {}
    for relative_path in ACTIVE_RELEASE_METADATA_FILES:
        path = root / relative_path
        text = path.read_text(encoding="utf-8")
        count = text.count(current_version)
        if count == 0:
            raise ReleaseError(
                f"active release metadata in {relative_path} does not reference "
                f"workspace version {current_version}"
            )
        # Marked blocks (the release notes' generated changes and
        # qualification record, and their hand-written prose) are written for
        # one release by scripts/release/notes.py. A filled qualification
        # record names the target version; it must not make the rest of the
        # file look candidate-aware, and the version bump must not rewrite
        # versions a change entry cites.
        outside = "".join(
            segment for segment, marked in marked_block_segments(text) if not marked
        )
        if version in outside:
            def edit(segment: str) -> str:
                segment = DEPENDENCY_EXAMPLE_VERSION.sub(
                    lambda match: match.group(0).replace(current_version, version),
                    segment,
                )
                return CURRENT_WORKSPACE_RELEASE_VERSION.sub(
                    lambda match: f"{match.group('prefix')}{version}{match.group('suffix')}",
                    segment,
                )
        else:
            def edit(segment: str) -> str:
                return replace_version_outside_evidence(segment, current_version, version)
        updated = "".join(
            segment if marked else edit(segment)
            for segment, marked in marked_block_segments(text)
        )
        changes[path] = updated.encode()
    return changes


MARKED_BLOCK = re.compile(
    r"<!-- (?P<name>[a-z-]+:[a-z-]+):start -->.*?<!-- (?P=name):end -->", re.S
)


def marked_block_segments(text: str) -> list[tuple[str, bool]]:
    """Split `text` into (segment, inside a marked block) pieces, in order."""
    segments: list[tuple[str, bool]] = []
    position = 0
    for match in MARKED_BLOCK.finditer(text):
        segments.append((text[position : match.start()], False))
        segments.append((match.group(0), True))
        position = match.end()
    segments.append((text[position:], False))
    return segments


def release_evidence_line(line: str, version: str) -> bool:
    """Whether `line` cites `version` as release evidence or history."""
    escaped = re.escape(version)
    return any(
        re.search(pattern.format(version=escaped), line, flags=re.IGNORECASE)
        for pattern in RELEASE_EVIDENCE_LINE_PATTERNS
    )


def replace_version_outside_evidence(
    text: str, current_version: str, version: str
) -> str:
    """The all-marker update, except on release evidence and history lines."""
    return "".join(
        line
        if release_evidence_line(line, current_version)
        else line.replace(current_version, version)
        for line in text.splitlines(keepends=True)
    )


def validate_active_release_metadata(root: Path, version: str) -> None:
    """Fail closed when active release metadata drifts from the workspace."""
    if len(ACTIVE_RELEASE_METADATA_FILES) != len(set(ACTIVE_RELEASE_METADATA_FILES)):
        raise ReleaseError("active release metadata contains duplicate paths")

    for relative_path in ACTIVE_RELEASE_METADATA_FILES:
        if any(
            relative_path == prefix or prefix in relative_path.parents
            for prefix in HISTORICAL_RELEASE_METADATA_PREFIXES
        ):
            raise ReleaseError(
                f"active release metadata {relative_path} is inside immutable history"
            )
        path = root / relative_path
        if not path.is_file():
            raise ReleaseError(f"active release metadata is missing: {relative_path}")
        text = path.read_text(encoding="utf-8")
        if version not in text:
            raise ReleaseError(
                f"active release metadata in {relative_path} does not reference "
                f"workspace version {version}"
            )
        stale_examples = sorted(
            {
                found
                for match in DEPENDENCY_EXAMPLE_VERSION.finditer(text)
                if (found := dependency_example_version(match)) != version
            }
        )
        if stale_examples:
            raise ReleaseError(
                f"active release metadata in {relative_path} has stale rvoip "
                f"dependency example versions: {stale_examples}; expected {version}"
            )

    validate_live_dependency_examples(root, version)


def dependency_example_version(match: re.Match[str]) -> str:
    """The version a DEPENDENCY_EXAMPLE_VERSION match pins.

    A leading `=`, `^` or `~` operator is dropped; a partial requirement is
    returned as written so that it never equals a full workspace version.
    """
    found = match.group("plain") or match.group("table") or match.group("renamed")
    return found.lstrip("=^~")


def live_dependency_scan_exempt(relative_path: Path) -> bool:
    """History that keeps the versions it was written for."""
    return (
        relative_path == CHANGELOG_PATH
        or VERSIONED_MIGRATION_GUIDE.match(relative_path.name) is not None
        or any(
            relative_path == prefix or prefix in relative_path.parents
            for prefix in HISTORICAL_RELEASE_METADATA_PREFIXES
        )
    )


def validate_live_dependency_examples(root: Path, version: str) -> None:
    """Reject stale RVoIP dependency pins in every live manifest and document.

    Cargo manifests, Markdown documentation and Rust sources (whose doc
    comments render on docs.rs) are scanned. A snippet must name exactly the
    workspace version, so that preparation can move it to the next release;
    a partial requirement such as "0.3" is stale as well. Only the changelog,
    versioned migration guides and HISTORICAL_RELEASE_METADATA_PREFIXES keep
    older versions.
    """
    stale: list[str] = []
    for directory, names, files in os.walk(root):
        names[:] = sorted(
            name for name in names if name not in LIVE_DEPENDENCY_SCAN_IGNORED_DIRS
        )
        base = Path(directory)
        for filename in sorted(files):
            path = base / filename
            if path.suffix not in LIVE_DEPENDENCY_SCAN_SUFFIXES:
                continue
            relative_path = path.relative_to(root)
            if live_dependency_scan_exempt(relative_path):
                continue
            try:
                text = path.read_text(encoding="utf-8")
            except UnicodeDecodeError:
                continue
            for match in DEPENDENCY_EXAMPLE_VERSION.finditer(text):
                found = dependency_example_version(match)
                if found != version:
                    line = text.count("\n", 0, match.start()) + 1
                    stale.append(f"{relative_path}:{line}={found}")
    if stale:
        raise ReleaseError(
            "live manifests and documentation contain stale rvoip dependency "
            f"versions; expected {version}: {stale}"
        )


CHANGELOG_PATH = Path("CHANGELOG.md")
CHANGELOG_UNRELEASED_HEADING = "## Unreleased"
CHANGELOG_SECTION_HEADING = re.compile(r"(?m)^## (?P<title>[^\n]+?)[ \t]*$")
CHANGELOG_VERSION_TITLE = re.compile(
    r"^(?P<version>\d+\.\d+\.\d+)(?: \u2014 \d{4}-\d{2}-\d{2})?$"
)


def changelog_sections(text: str) -> list[tuple[str, int, int]]:
    """Return (title, body start, body end) for each level-two section."""
    headings = list(CHANGELOG_SECTION_HEADING.finditer(text))
    return [
        (
            match.group("title"),
            match.end(),
            headings[index + 1].start() if index + 1 < len(headings) else len(text),
        )
        for index, match in enumerate(headings)
    ]


def changelog_body_has_entries(body: str) -> bool:
    """A section counts only if it says something beyond subsection headings."""
    body = re.sub(r"(?s)<!--.*?-->", "", body)
    return any(
        line.strip() and not line.lstrip().startswith("#")
        for line in body.splitlines()
    )


def changelog_version_section(text: str, version: str) -> tuple[int, int] | None:
    matches = [
        (start, end)
        for title, start, end in changelog_sections(text)
        if (found := CHANGELOG_VERSION_TITLE.match(title))
        and found.group("version") == version
    ]
    if len(matches) > 1:
        raise ReleaseError(f"{CHANGELOG_PATH} has more than one {version} section")
    return matches[0] if matches else None


def planned_changelog_edits(
    root: Path, version: str, today: dt.date | None = None
) -> dict[Path, bytes]:
    """Move the Unreleased entries under the release heading.

    Every release must say what changed. Preparation refuses to bump versions
    while `## Unreleased` is empty, unless the release section was already
    written by hand, and never leaves entries in both places.
    """
    path = root / CHANGELOG_PATH
    text = path.read_text(encoding="utf-8")
    unreleased = [
        (start, end)
        for title, start, end in changelog_sections(text)
        if title == CHANGELOG_UNRELEASED_HEADING[3:]
    ]
    if len(unreleased) != 1:
        raise ReleaseError(
            f"{CHANGELOG_PATH} must have exactly one '{CHANGELOG_UNRELEASED_HEADING}' section"
        )
    start, end = unreleased[0]
    pending = changelog_body_has_entries(text[start:end])
    existing = changelog_version_section(text, version)
    if existing is not None:
        if pending:
            raise ReleaseError(
                f"{CHANGELOG_PATH} has entries under both "
                f"'{CHANGELOG_UNRELEASED_HEADING}' and '## {version}'; "
                "move them into one section"
            )
        return {}
    if not pending:
        raise ReleaseError(
            f"{CHANGELOG_PATH} has no entries under '{CHANGELOG_UNRELEASED_HEADING}'; "
            f"describe what changed in {version} before preparing the release"
        )
    date = (today or dt.datetime.now(dt.timezone.utc).date()).isoformat()
    updated = (
        text[:start]
        + f"\n\n## {version} \u2014 {date}\n"
        + "\n"
        + text[start:end].strip("\n")
        + ("\n\n" if end < len(text) else "\n")
        + text[end:]
    )
    return {path: updated.encode()}


def validate_changelog_release(root: Path, version: str) -> None:
    """Reject a release whose changelog does not describe it."""
    path = root / CHANGELOG_PATH
    if not path.is_file():
        raise ReleaseError(f"{CHANGELOG_PATH} is missing")
    text = path.read_text(encoding="utf-8")
    section = changelog_version_section(text, version)
    if section is None:
        raise ReleaseError(f"{CHANGELOG_PATH} has no '## {version}' section")
    if not changelog_body_has_entries(text[section[0] : section[1]]):
        raise ReleaseError(f"{CHANGELOG_PATH} section '## {version}' is empty")


# scripts/release/notes.py writes this into every section a person must write.
RELEASE_NOTES_TODO = "RELEASE-NOTES-TODO"
RELEASE_NOTES_CRATE_COUNT = re.compile(r"\ball\s+([0-9]+)\s+public\s+crates\b")


def validate_release_notes_final(root: Path, version: str) -> None:
    """Reject publication while candidate-only documentation is unresolved."""
    path = root / "docs/release/RELEASE_NOTES_NEXT.md"
    text = path.read_text(encoding="utf-8")
    required = (
        version,
        "Jambonz OSS",
        "Performance evaluation",
        "Qualification record",
        "protected",
    )
    missing = [value for value in required if value not in text]
    if missing:
        raise ReleaseError(f"release notes lack required final evidence: {missing}")
    if RELEASE_NOTES_TODO in text:
        raise ReleaseError(
            f"release notes still contain {RELEASE_NOTES_TODO} placeholders that "
            "Prepare release PR left for a person to write: "
            + "; ".join(
                line.strip()[:100] for line in text.splitlines() if RELEASE_NOTES_TODO in line
            )
        )
    forbidden = ("Candidate Release Notes", "**Pending.**", "result pending")
    present = [value for value in forbidden if value in text]
    if present:
        raise ReleaseError(
            "release notes still contain candidate-only qualification markers: "
            f"{present}"
        )
    expected = expected_package_count(root)
    counts = sorted(
        {int(found) for found in RELEASE_NOTES_CRATE_COUNT.findall(text)} - {expected}
    )
    if counts:
        raise ReleaseError(
            f"release notes give the public crate count as {counts}; "
            f"this tree publishes {expected}"
        )


def workspace_version_at(root: Path, revision: str) -> str:
    text = run(["git", "show", f"{revision}:Cargo.toml"], cwd=root).stdout
    return tomllib.loads(text)["workspace"]["package"]["version"]


def notes_final(root: Path, version: str | None, since: str | None) -> None:
    """Fail a version-bump pull request whose changelog or notes are not final.

    This is the check publication runs, moved to the bump PR's PR Gate, so
    "notes not final" is found before qualification instead of after it.
    A PR that does not change the workspace version is skipped.
    """

    current = tomllib.loads((root / "Cargo.toml").read_text(encoding="utf-8"))[
        "workspace"
    ]["package"]["version"]
    if since is not None and workspace_version_at(root, since) == current:
        print(f"workspace version {current} is unchanged since {since}; not a release bump")
        return
    target = version or current
    if target != current:
        raise ReleaseError(f"workspace version is {current}, not {target}")
    validate_changelog_release(root, target)
    validate_release_notes_final(root, target)
    print(f"changelog and release notes are final for {target}")


def write_atomic(path: Path, payload: bytes) -> None:
    existing_mode = path.stat().st_mode & 0o7777 if path.exists() else None
    path.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.NamedTemporaryFile(dir=path.parent, delete=False) as temporary:
        temporary.write(payload)
        temporary.flush()
        os.fsync(temporary.fileno())
        temp_path = Path(temporary.name)
    if existing_mode is not None:
        os.chmod(temp_path, existing_mode)
    os.replace(temp_path, path)


def expected_package_count(root: Path) -> int:
    """Return the publishable package count the tree at `root` declares.

    The publisher runs this tool from current main against an older qualified
    candidate. A crate added to main after qualification must not change what
    the candidate is expected to contain, so the count comes from the
    candidate's own copy of this file, falling back to this tool's count.
    """

    source = root / "scripts" / "release.py"
    try:
        match = EXPECTED_PACKAGE_COUNT_LINE.search(source.read_text(encoding="utf-8"))
    except OSError:
        match = None
    return int(match.group(1)) if match else EXPECTED_PACKAGE_COUNT


def validate_workspace(
    root: Path,
    version: str,
    *,
    locked: bool,
) -> tuple[dict[str, dict[str, Any]], list[str]]:
    metadata = cargo_metadata(root, locked=locked)
    packages = publishable_packages(metadata)
    expected = expected_package_count(root)
    if len(packages) != expected:
        raise ReleaseError(
            f"expected {expected} publishable workspace packages, "
            f"found {len(packages)}"
        )
    wrong = sorted(
        f"{name}@{package['version']}"
        for name, package in packages.items()
        if package["version"] != version
    )
    if wrong:
        raise ReleaseError(f"workspace packages are not unified at {version}: {wrong}")
    root_manifest = (root / "Cargo.toml").read_text()
    active = False
    dependency_versions: dict[str, str] = {}
    for line in root_manifest.splitlines():
        stripped = line.strip()
        if stripped == "[workspace.dependencies]":
            active = True
            continue
        if active and stripped.startswith("["):
            active = False
        if not active or "=" not in line:
            continue
        name = line.split("=", 1)[0].strip()
        if name not in packages:
            continue
        match = re.search(r'version\s*=\s*"([^"]+)"', line)
        if not match:
            raise ReleaseError(f"internal dependency {name} lacks a version")
        dependency_versions[name] = match.group(1)
    wrong_dependencies = sorted(
        f"{name}@{value}"
        for name, value in dependency_versions.items()
        if value != version
    )
    if wrong_dependencies:
        raise ReleaseError(
            f"internal workspace requirements are not {version}: {wrong_dependencies}"
        )
    validate_member_dependency_versions(packages, version)
    for package in packages.values():
        manifest = Path(package["manifest_path"]).read_text()
        package_section = manifest.split("[package]", 1)[1].split("\n[", 1)[0]
        if not re.search(r"(?m)^version\.workspace\s*=\s*true(?:\s*#.*)?$", package_section):
            raise ReleaseError(
                f"{package['name']} does not inherit version.workspace"
            )
    validate_changelog_release(root, version)
    ordered = topological_order(packages)
    return packages, ordered


def crates_io_version(name: str, version: str) -> dict[str, Any] | None:
    url = f"https://crates.io/api/v1/crates/{name}/{version}"
    request = urllib.request.Request(url, headers={"User-Agent": USER_AGENT})
    try:
        with urllib.request.urlopen(request, timeout=20) as response:
            payload = json.load(response)
    except urllib.error.HTTPError as error:
        if error.code == 404:
            return None
        raise ReleaseError(f"crates.io returned HTTP {error.code} for {name}@{version}")
    except Exception as error:
        raise ReleaseError(f"crates.io lookup failed for {name}@{version}: {error}")
    value = payload.get("version")
    if not isinstance(value, dict):
        raise ReleaseError(f"crates.io response lacks version data for {name}@{version}")
    return value


def crates_io_latest(name: str) -> str:
    url = f"https://crates.io/api/v1/crates/{name}"
    request = urllib.request.Request(url, headers={"User-Agent": USER_AGENT})
    try:
        with urllib.request.urlopen(request, timeout=20) as response:
            payload = json.load(response)
        crate = payload["crate"]
        return crate.get("newest_version") or crate.get("max_version") or "UNKNOWN"
    except urllib.error.HTTPError as error:
        if error.code == 404:
            return "UNPUBLISHED"
        return f"HTTP-{error.code}"
    except Exception as error:
        return f"ERROR-{type(error).__name__}"


def audit(root: Path) -> None:
    packages = publishable_packages(cargo_metadata(root, locked=False))
    ordered = topological_order(packages)
    with concurrent.futures.ThreadPoolExecutor(max_workers=8) as executor:
        futures = {
            name: executor.submit(crates_io_latest, name) for name in packages
        }
        latest = {name: future.result() for name, future in futures.items()}
    print(f"{'SEQ':>3}  {'CRATE':<28} {'LOCAL':<10} {'CRATES.IO':<14}")
    print("-" * 62)
    for sequence, name in enumerate(ordered, 1):
        print(
            f"{sequence:>3}  {name:<28} "
            f"{packages[name]['version']:<10} {latest[name]:<14}"
        )
    print(f"\n{len(ordered)} publishable workspace packages; one unified release graph.")


def prepare(root: Path, version: str) -> None:
    ensure_clean(root)
    metadata = cargo_metadata(root, locked=True)
    packages = publishable_packages(metadata)
    expected = expected_package_count(root)
    if len(packages) != expected:
        raise ReleaseError(
            f"expected {expected} publishable packages, found {len(packages)}"
        )
    local_max = max(version_tuple(package["version"]) for package in packages.values())
    if version_tuple(version) < local_max:
        raise ReleaseError(
            f"target {version} would move a package backward from "
            f"{'.'.join(str(part) for part in local_max)}"
        )
    existing = sorted(
        name for name in packages if crates_io_version(name, version) is not None
    )
    if existing:
        raise ReleaseError(
            f"cannot prepare an already-published version for: {existing}"
        )
    root_manifest = root / "Cargo.toml"
    current_version = tomllib.loads(root_manifest.read_text(encoding="utf-8"))[
        "workspace"
    ]["package"]["version"]
    edits = planned_version_edits(root, packages, version)
    edits.update(planned_release_metadata_edits(root, current_version, version))
    edits.update(planned_changelog_edits(root, version))
    lock_paths = release_lock_paths(root)
    originals = {
        path: path.read_bytes() if path.exists() else None
        for path in [*edits, *lock_paths]
    }
    try:
        for path, payload in edits.items():
            write_atomic(path, payload)
        refresh_release_lockfiles(root)
        validate_release_lockfiles(root)
        validate_workspace(root, version, locked=True)
        # Every dependency snippet must have moved with the release, including
        # ones in files preparation does not rewrite.
        validate_active_release_metadata(root, version)
        run(
            ["cargo", "check", "--workspace", "--all-targets", "--locked"],
            cwd=root,
            capture=False,
        )
    except Exception:
        for path, payload in originals.items():
            if payload is None:
                path.unlink(missing_ok=True)
            else:
                write_atomic(path, payload)
        raise
    print(f"prepared all {len(packages)} workspace packages at {version}")
    print("review and commit the manifest and lockfile changes before verification")


class ReleaseLog:
    def __init__(self, root: Path, version: str, operation: str):
        timestamp = dt.datetime.now(dt.timezone.utc).strftime("%Y%m%dT%H%M%SZ")
        self.directory = (
            root / "target/release-logs" / version / f"{timestamp}-{operation}"
        )
        self.directory.mkdir(parents=True, exist_ok=False)
        self.text_path = self.directory / "commands.log"
        self.events_path = self.directory / "events.jsonl"
        # Publication uploads one topological level concurrently.
        self.lock = threading.Lock()

    def message(self, value: str) -> None:
        with self.lock:
            print(value, flush=True)
            with self.text_path.open("a") as stream:
                stream.write(value + "\n")

    def event(self, kind: str, **values: Any) -> None:
        payload = {"at": utc_now(), "kind": kind, **values}
        with self.lock:
            with self.events_path.open("a") as stream:
                stream.write(json.dumps(payload, sort_keys=True, separators=(",", ":")) + "\n")

    def command(self, argv: list[str], cwd: Path) -> None:
        self.message(f"$ {' '.join(argv)}")
        self.event("command", argv=argv)
        with self.text_path.open("a") as stream:
            process = subprocess.Popen(
                argv,
                cwd=cwd,
                text=True,
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
            )
            assert process.stdout is not None
            for line in process.stdout:
                with self.lock:
                    print(line, end="", flush=True)
                    stream.write(line)
            code = process.wait()
        self.event("command-result", argv=argv, exit_status=code)
        if code:
            raise ReleaseError(f"command failed ({code}): {' '.join(argv)}")

    def command_capture(self, argv: list[str], cwd: Path) -> str:
        self.message(f"$ {' '.join(argv)}")
        self.event("command", argv=argv)
        completed = subprocess.run(
            argv,
            cwd=cwd,
            text=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            check=False,
        )
        output = completed.stdout or ""
        with self.lock:
            print(output, end="", flush=True)
            with self.text_path.open("a") as stream:
                stream.write(output)
        self.event(
            "command-result",
            argv=argv,
            exit_status=completed.returncode,
        )
        if completed.returncode:
            raise ReleaseError(
                f"command failed ({completed.returncode}): {' '.join(argv)}"
            )
        return output


def relative_or_absolute(root: Path, path: Path) -> str:
    return path.relative_to(root).as_posix() if path.is_relative_to(root) else str(path)


def load_json_object(path: Path, description: str) -> dict[str, Any]:
    try:
        payload = json.loads(path.read_text())
    except (OSError, json.JSONDecodeError) as error:
        raise ReleaseError(f"cannot read {description} {path}: {error}") from error
    if not isinstance(payload, dict):
        raise ReleaseError(f"{description} must be a JSON object: {path}")
    return payload


def require_nonempty_string(value: Any, field: str) -> str:
    if not isinstance(value, str) or not value.strip():
        raise ReleaseError(f"targeted delta attestation requires non-empty {field}")
    return value


def require_timestamp(value: Any, field: str) -> str:
    timestamp = require_nonempty_string(value, field)
    try:
        parsed = dt.datetime.fromisoformat(timestamp.replace("Z", "+00:00"))
    except ValueError as error:
        raise ReleaseError(
            f"targeted delta attestation requires ISO-8601 {field}"
        ) from error
    if parsed.tzinfo is None or parsed.utcoffset() is None:
        raise ReleaseError(f"targeted delta attestation requires timezone-aware {field}")
    return timestamp


def targeted_delta_path_allowed(path: str) -> bool:
    return path in TARGETED_DELTA_EXACT_PATHS or path.startswith(
        TARGETED_DELTA_PATH_PREFIXES
    )


def verify_attested_command(
    record: Any,
    *,
    name: str,
    argv: tuple[str, ...],
    head: str,
) -> None:
    if not isinstance(record, dict):
        raise ReleaseError(f"targeted command {name!r} must be a JSON object")
    if record.get("name") != name:
        raise ReleaseError(f"targeted command name mismatch for {name!r}")
    if record.get("argv") != list(argv):
        raise ReleaseError(f"targeted command argv mismatch for {name!r}")
    if record.get("exit_status") != 0:
        raise ReleaseError(f"targeted command {name!r} did not attest exit status 0")
    if record.get("git_commit") != head:
        raise ReleaseError(f"targeted command {name!r} is not bound to release commit")


def verify_targeted_delta_attestation(
    root: Path,
    version: str,
    head: str,
    attestation_value: str,
    log: ReleaseLog,
) -> tuple[dict[str, Any], list[tuple[str, list[str]]]]:
    attestation = Path(attestation_value)
    if not attestation.is_absolute():
        attestation = root / attestation
    if not attestation.is_file():
        raise ReleaseError(f"missing targeted delta attestation: {attestation}")
    payload = load_json_object(attestation, "targeted delta attestation")
    if payload.get("schema") != TARGETED_DELTA_ATTESTATION_SCHEMA:
        raise ReleaseError("unexpected targeted delta attestation schema")
    if version != TARGETED_DELTA_VERSION:
        raise ReleaseError(
            f"targeted delta mode is limited to release {TARGETED_DELTA_VERSION}"
        )

    release = payload.get("release")
    if not isinstance(release, dict):
        raise ReleaseError("targeted delta attestation lacks release metadata")
    if release.get("version") != version:
        raise ReleaseError("targeted delta attestation version mismatch")
    if release.get("git_commit") != head or not COMMIT_SHA.fullmatch(head):
        raise ReleaseError("targeted delta attestation release commit mismatch")
    if release.get("vcon_schema_commit") != VCON_SCHEMA_COMMIT:
        raise ReleaseError("targeted delta attestation vCon schema commit mismatch")

    base_commit = release.get("base_commit")
    if not isinstance(base_commit, str) or not COMMIT_SHA.fullmatch(base_commit):
        raise ReleaseError("targeted delta base commit must be a full lowercase SHA-1")
    try:
        resolved_base = git_output(
            root, "rev-parse", "--verify", f"{base_commit}^{{commit}}"
        )
    except ReleaseError as error:
        raise ReleaseError(
            f"targeted delta base commit does not exist: {base_commit}"
        ) from error
    if resolved_base != base_commit:
        raise ReleaseError("targeted delta base commit did not resolve exactly")
    try:
        expected_base = git_output(
            root,
            "rev-parse",
            "--verify",
            f"refs/tags/{TARGETED_DELTA_BASE_TAG}^{{commit}}",
        )
    except ReleaseError as error:
        raise ReleaseError(
            f"targeted delta requires immutable base tag {TARGETED_DELTA_BASE_TAG}"
        ) from error
    if base_commit != expected_base:
        raise ReleaseError(
            "targeted delta base commit must be the commit identified by "
            f"{TARGETED_DELTA_BASE_TAG}"
        )
    ancestor = run(
        ["git", "merge-base", "--is-ancestor", base_commit, head],
        cwd=root,
        check=False,
    )
    if ancestor.returncode:
        raise ReleaseError("targeted delta base commit is not an ancestor of release")

    actual_paths = sorted(
        line
        for line in git_output(
            root,
            "diff",
            "--name-only",
            "--diff-filter=ACDMRTUXB",
            base_commit,
            head,
        ).splitlines()
        if line
    )
    disallowed_paths = [
        path for path in actual_paths if not targeted_delta_path_allowed(path)
    ]
    if disallowed_paths:
        raise ReleaseError(
            "targeted delta contains paths outside the hard-coded vCon release "
            f"policy: {disallowed_paths}"
        )
    allowed_paths = payload.get("allowed_changed_paths")
    if (
        not isinstance(allowed_paths, list)
        or not allowed_paths
        or any(not isinstance(path, str) or not path for path in allowed_paths)
        or allowed_paths != sorted(set(allowed_paths))
    ):
        raise ReleaseError(
            "targeted delta allowed_changed_paths must be a non-empty sorted unique list"
        )
    if actual_paths != allowed_paths:
        missing = sorted(set(actual_paths) - set(allowed_paths))
        excess = sorted(set(allowed_paths) - set(actual_paths))
        raise ReleaseError(
            "targeted delta changed paths differ from the exact allowlist "
            f"(not allowed: {missing}; not changed: {excess})"
        )

    command_records = payload.get("commands")
    if not isinstance(command_records, list):
        raise ReleaseError("targeted delta attestation lacks command records")
    by_name: dict[str, dict[str, Any]] = {}
    for record in command_records:
        if not isinstance(record, dict) or not isinstance(record.get("name"), str):
            raise ReleaseError("targeted delta command record is malformed")
        name = record["name"]
        if name in by_name:
            raise ReleaseError(f"duplicate targeted command record: {name}")
        by_name[name] = record
    expected_names = {name for name, _ in TARGETED_DELTA_COMMANDS}
    if set(by_name) != expected_names:
        raise ReleaseError(
            "targeted command names differ from the approved matrix "
            f"(missing: {sorted(expected_names - set(by_name))}; "
            f"unexpected: {sorted(set(by_name) - expected_names)})"
        )
    commands: list[tuple[str, list[str]]] = []
    for name, argv in TARGETED_DELTA_COMMANDS:
        verify_attested_command(by_name[name], name=name, argv=argv, head=head)
        commands.append((name, list(argv)))

    postgresql = payload.get("postgresql")
    if not isinstance(postgresql, dict) or postgresql.get("live_database") is not True:
        raise ReleaseError("targeted delta requires explicit live PostgreSQL evidence")
    if postgresql.get("ephemeral_database") is not True:
        raise ReleaseError("targeted delta PostgreSQL evidence must use an ephemeral database")
    server_version = require_nonempty_string(
        postgresql.get("server_version"), "postgresql.server_version"
    )
    environment = postgresql.get("environment")
    if not isinstance(environment, dict):
        raise ReleaseError("targeted delta lacks PostgreSQL environment metadata")
    postgres_environment = {
        "provider": require_nonempty_string(
            environment.get("provider"), "postgresql.environment.provider"
        ),
        "image": require_nonempty_string(
            environment.get("image"), "postgresql.environment.image"
        ),
        "database": require_nonempty_string(
            environment.get("database"), "postgresql.environment.database"
        ),
        "run_id": require_nonempty_string(
            environment.get("run_id"), "postgresql.environment.run_id"
        ),
    }
    if environment != postgres_environment:
        raise ReleaseError(
            "PostgreSQL environment must contain exactly provider, image, database, and run_id"
        )
    postgres_command = postgresql.get("command")
    verify_attested_command(
        postgres_command,
        name="postgres-core-store-live",
        argv=TARGETED_POSTGRES_COMMAND,
        head=head,
    )
    evidence = postgresql.get("evidence")
    if not isinstance(evidence, dict):
        raise ReleaseError("targeted delta lacks PostgreSQL evidence metadata")
    evidence_value = require_nonempty_string(
        evidence.get("path"), "postgresql.evidence.path"
    )
    evidence_path = Path(evidence_value)
    if not evidence_path.is_absolute():
        evidence_path = root / evidence_path
    if not evidence_path.is_file():
        raise ReleaseError(f"missing PostgreSQL evidence file: {evidence_path}")
    evidence_sha256 = evidence.get("sha256")
    actual_evidence_sha256 = hashlib.sha256(evidence_path.read_bytes()).hexdigest()
    if (
        not isinstance(evidence_sha256, str)
        or not re.fullmatch(r"[0-9a-f]{64}", evidence_sha256)
        or evidence_sha256 != actual_evidence_sha256
    ):
        raise ReleaseError("PostgreSQL evidence SHA-256 mismatch")
    evidence_payload = load_json_object(
        evidence_path, "targeted delta PostgreSQL evidence"
    )
    expected_evidence = {
        "schema": TARGETED_POSTGRES_EVIDENCE_SCHEMA,
        "git_commit": head,
        "argv": list(TARGETED_POSTGRES_COMMAND),
        "exit_status": 0,
        "live_database": True,
        "ephemeral_database": True,
        "server_version": server_version,
        "environment": postgres_environment,
    }
    for field, expected_value in expected_evidence.items():
        if evidence_payload.get(field) != expected_value:
            raise ReleaseError(
                f"PostgreSQL evidence {field} does not match the release"
            )
    postgres_recorded_at = require_timestamp(
        evidence_payload.get("recorded_at"), "postgresql.recorded_at"
    )

    approval = payload.get("approval")
    if not isinstance(approval, dict):
        raise ReleaseError("targeted delta attestation lacks approval metadata")
    approved_by = require_nonempty_string(
        approval.get("approved_by"), "approval.approved_by"
    )
    approved_at = require_timestamp(
        approval.get("approved_at"), "approval.approved_at"
    )
    rationale = require_nonempty_string(
        approval.get("rationale"), "approval.rationale"
    )

    attestation_sha256 = hashlib.sha256(attestation.read_bytes()).hexdigest()
    qualification = {
        "mode": "targeted-delta",
        "disposition": "APPROVED-TARGETED-DELTA",
        "strict_automated_status": "NOT-RERUN",
        "workspace_test_status": "TARGETED-ONLY",
        "base_commit": base_commit,
        "vcon_schema_commit": VCON_SCHEMA_COMMIT,
        "changed_paths": actual_paths,
        "changed_path_count": len(actual_paths),
        "targeted_command_count": len(commands),
        "attestation_path": relative_or_absolute(root, attestation),
        "attestation_sha256": attestation_sha256,
        "approved_by": approved_by,
        "approved_at": approved_at,
        "rationale": rationale,
        "postgresql": {
            "status": "ATTESTED-PASS",
            "live_database": True,
            "ephemeral_database": True,
            "server_version": server_version,
            "environment": postgres_environment,
            "recorded_at": postgres_recorded_at,
            "command": list(TARGETED_POSTGRES_COMMAND),
            "evidence_path": relative_or_absolute(root, evidence_path),
            "evidence_sha256": evidence_sha256,
        },
    }
    log.event(
        "targeted-delta-attestation",
        path=qualification["attestation_path"],
        sha256=attestation_sha256,
        base_commit=base_commit,
        vcon_schema_commit=VCON_SCHEMA_COMMIT,
        changed_path_count=len(actual_paths),
        targeted_command_count=len(commands),
        postgres_evidence_sha256=evidence_sha256,
    )
    return qualification, commands


def verify_beta_reporting(
    root: Path,
    version: str,
    beta_report_root: str | None,
    beta_exception_attestation: str | None,
    beta_carry_forward_attestation: str | None,
    log: ReleaseLog,
) -> dict[str, Any]:
    supplied = [
        value
        for value in (
            beta_report_root,
            beta_exception_attestation,
            beta_carry_forward_attestation,
        )
        if value
    ]
    if len(supplied) > 1:
        raise ReleaseError(
            "strict, exception, and carry-forward beta inputs are mutually exclusive"
        )
    if beta_carry_forward_attestation:
        attestation = Path(beta_carry_forward_attestation)
        if not attestation.is_absolute():
            attestation = root / attestation
        verifier = root / "scripts/release_carry_forward_attestation.py"
        command = [
            sys.executable,
            str(verifier),
            "verify",
            "--attestation",
            str(attestation),
            "--version",
            version,
        ]
        log.command(command, root)
        payload = load_json_object(attestation, "carry-forward attestation")
        release = payload.get("release")
        inherited = payload.get("inherited_beta_background")
        current = payload.get("current_evidence")
        if not isinstance(release, dict) or not isinstance(inherited, dict):
            raise ReleaseError("carry-forward attestation lacks release metadata")
        if not isinstance(current, dict):
            raise ReleaseError("carry-forward attestation lacks current evidence")
        return {
            "mode": "owner-approved-carry-forward",
            "disposition": release.get("disposition"),
            "strict_automated_status": release.get("beta_suite"),
            "current_workspace_verification": "PASS",
            "inherited_beta_background": inherited,
            "current_canonical_2k": current.get("canonical_2k"),
            "attestation_path": relative_or_absolute(root, attestation),
            "attestation_sha256": hashlib.sha256(attestation.read_bytes()).hexdigest(),
        }
    if beta_exception_attestation:
        attestation = Path(beta_exception_attestation)
        if not attestation.is_absolute():
            attestation = root / attestation
        verifier = root / "scripts/release_exception_attestation.py"
        command = [
            sys.executable,
            str(verifier),
            "verify",
            "--attestation",
            str(attestation),
            "--version",
            version,
        ]
        log.command(command, root)
        payload = json.loads(attestation.read_text())
        return {
            "mode": "owner-approved-exception",
            "disposition": payload["release"]["disposition"],
            "strict_automated_status": payload["release"][
                "strict_automated_status"
            ],
            "attestation_path": relative_or_absolute(root, attestation),
            "attestation_sha256": hashlib.sha256(attestation.read_bytes()).hexdigest(),
        }

    crate = root / "crates/sip/rvoip-sip"
    reporter = crate / "scripts/beta_release_report.py"
    docs = crate / "docs"
    modern_attestation = docs / "QUALIFICATION_REPORT_ATTESTATION.json"
    modern_summary = docs / "QUALIFICATION_SUMMARY.json"
    if beta_report_root is None and modern_attestation.is_file():
        modern_reporter = root / "scripts/release/render_qualification_reports.py"
        command = [
            sys.executable,
            str(modern_reporter),
            "verify",
            "--directory",
            str(docs),
        ]
        log.command(command, root)
        summary = load_json_object(modern_summary, "remote qualification summary")
        release = summary.get("release")
        qualification = summary.get("qualification")
        if not (
            summary.get("schema") == REMOTE_REPORT_SUMMARY_SCHEMA
            and isinstance(release, dict)
            and release.get("version") == version
            and isinstance(release.get("candidate_sha"), str)
            and COMMIT_SHA.fullmatch(release["candidate_sha"])
            and isinstance(qualification, dict)
            and qualification.get("profile") in RELEASE_QUALIFICATION_PROFILES
            and qualification.get("status") == "PASS"
            and qualification.get("gate_count", 0) > 108
            and qualification.get("fresh_count", 0)
            + qualification.get("reused_count", 0)
            == qualification.get("gate_count")
            and qualification.get("legacy_required_count") == 108
            and qualification.get("legacy_covered_count") == 108
        ):
            raise ReleaseError(
                "current protected qualification reports do not qualify this version"
            )
        return {
            "mode": "strict",
            "format": "protected-remote-report",
            "disposition": "RELEASE-CANDIDATE",
            "strict_automated_status": "PASS",
            "version": version,
            "git_commit": release["candidate_sha"],
            "gate_count": qualification["gate_count"],
            "report_root": "docs-current",
            "attestation_path": relative_or_absolute(root, modern_attestation),
            "attestation_sha256": hashlib.sha256(
                modern_attestation.read_bytes()
            ).hexdigest(),
        }
    command = [
        sys.executable,
        str(reporter),
        "verify",
        "--docs-root",
        str(docs),
    ]
    if beta_report_root:
        command.extend(["--report-root", beta_report_root])
    log.command(command, root)
    return {
        "mode": "strict",
        "disposition": "RELEASE-CANDIDATE",
        "strict_automated_status": "PASS",
        "report_root": beta_report_root or "docs-current",
    }


def sip_policy_archive_check(archive: Path) -> list[str]:
    return [
        sys.executable,
        "scripts/ci/check_sip_policy_provenance.py",
        "--archive",
        str(archive),
    ]


def package_artifact(
    root: Path, name: str, version: str, log: ReleaseLog
) -> tuple[Path, str]:
    artifact = root / "target/package" / f"{name}-{version}.crate"
    artifact.unlink(missing_ok=True)
    log.command(
        ["cargo", "package", "-p", name, "--locked", "--no-verify"],
        root,
    )
    if not artifact.is_file():
        raise ReleaseError(f"cargo package did not create {artifact}")
    if name == SIP_POLICY_PACKAGE:
        log.command(sip_policy_archive_check(artifact), root)
    digest = hashlib.sha256(artifact.read_bytes()).hexdigest()
    log.event(
        "package",
        crate=name,
        version=version,
        path=artifact.relative_to(root).as_posix(),
        sha256=digest,
        bytes=artifact.stat().st_size,
    )
    return artifact, digest


def package_file_manifest(
    root: Path, name: str, version: str, log: ReleaseLog
) -> tuple[list[str], str]:
    output = log.command_capture(
        ["cargo", "package", "-p", name, "--list", "--locked"],
        root,
    )
    paths = [line.strip() for line in output.splitlines() if line.strip()]
    if not paths or len(paths) != len(set(paths)):
        raise ReleaseError(f"invalid or duplicate package file list for {name}")
    for path in paths:
        candidate = Path(path)
        if candidate.is_absolute() or ".." in candidate.parts:
            raise ReleaseError(f"unsafe package path for {name}: {path!r}")
    if "Cargo.toml" not in paths or "Cargo.toml.orig" not in paths:
        raise ReleaseError(f"package file list for {name} lacks Cargo manifests")
    digest = hashlib.sha256(("\n".join(paths) + "\n").encode()).hexdigest()
    log.event(
        "package-file-manifest",
        crate=name,
        version=version,
        file_count=len(paths),
        sha256=digest,
    )
    return paths, digest


def write_verification_receipt(
    root: Path,
    version: str,
    head: str,
    ordered: list[str],
    log: ReleaseLog,
    package_hashes: dict[str, str],
    package_file_hashes: dict[str, str],
    beta_qualification: dict[str, Any],
    verification_scope: dict[str, Any],
) -> None:
    receipt = {
        "schema": VERIFICATION_RECEIPT_SCHEMA,
        "verified_at": utc_now(),
        "version": version,
        "git_commit": head,
        "package_count": len(ordered),
        "ordered_packages": ordered,
        "package_sha256": package_hashes,
        "package_file_manifest_sha256": package_file_hashes,
        "beta_qualification": beta_qualification,
        "verification_scope": verification_scope,
        "package_hash_scope": (
            "Pre-publication .crate hashes exist only where all target-version "
            "registry dependencies were already resolvable. Publication records "
            "every final .crate hash after leaf-first dependency visibility."
        ),
        "log_directory": log.directory.relative_to(root).as_posix(),
    }
    destination = root / "target/release-logs" / version / "verification.json"
    write_atomic(
        destination,
        (json.dumps(receipt, indent=2, sort_keys=True) + "\n").encode(),
    )
    log.event("verification-receipt", path=destination.relative_to(root).as_posix())


def canonical_json_sha256(value: Any) -> str:
    payload = (json.dumps(value, sort_keys=True, separators=(",", ":")) + "\n").encode()
    return hashlib.sha256(payload).hexdigest()


def required_qualification_profiles(version: str) -> tuple[str, ...]:
    """The qualification profiles that may publish this version."""

    parts = version_tuple(version)
    if parts < BENCH_REQUIRED_FROM:
        return RELEASE_QUALIFICATION_PROFILES
    if parts[2] == 0:
        return ("release-minor",)
    return ("release-patch", "release-minor", "release-patch-smoke")


def verify_remote_qualification(
    root: Path,
    version: str,
    head: str,
    qualification_path: str,
    log: ReleaseLog,
) -> dict[str, Any]:
    path = Path(qualification_path)
    if not path.is_absolute():
        path = root / path
    if not path.is_file():
        raise ReleaseError(f"missing remote qualification aggregate: {path}")
    aggregate = load_json_object(path, "remote qualification aggregate")
    catalog_path = root / "scripts/release/gates.json"
    catalog = load_json_object(catalog_path, "release gate catalog")
    if catalog.get("schema") != REMOTE_GATE_CATALOG_SCHEMA:
        raise ReleaseError("release gate catalog has an unsupported schema")
    profile = aggregate.get("profile")
    allowed_profiles = required_qualification_profiles(version)
    if profile not in allowed_profiles:
        raise ReleaseError(
            f"{version} must be qualified with one of {list(allowed_profiles)}, "
            f"not {profile!r}"
        )
    expected_gates = catalog.get("profiles", {}).get(profile)
    coverage = catalog.get("remote_release_legacy_coverage", {})
    accepted = aggregate.get("accepted_gates")
    accepted_ids = (
        [item.get("gate_id") for item in accepted]
        if isinstance(accepted, list)
        and all(isinstance(item, dict) for item in accepted)
        else []
    )
    expected_catalog_hash = canonical_json_sha256(catalog)
    valid = (
        aggregate.get("schema") == REMOTE_QUALIFICATION_SCHEMA
        and aggregate.get("status") == "PASS"
        and aggregate.get("failures") == []
        and aggregate.get("candidate_sha") == head
        and aggregate.get("catalog_sha256") == expected_catalog_hash
        and isinstance(expected_gates, list)
        and len(expected_gates) > 44
        and coverage.get("required_legacy_count") == 108
        and coverage.get("profile_legacy_count") == 108
        and coverage.get("unautomated_legacy_ids") == []
        and aggregate.get("gate_count") == len(expected_gates)
        and len(accepted_ids) == len(expected_gates)
        and len(set(accepted_ids)) == len(accepted_ids)
        and set(accepted_ids) == set(expected_gates)
        and aggregate.get("fresh_count", 0) >= 4
        and aggregate.get("fresh_count", 0) + aggregate.get("reused_count", 0)
        == len(expected_gates)
    )
    if not valid:
        raise ReleaseError(
            f"remote qualification does not bind the complete {profile} "
            "profile to this release commit"
        )
    aggregate_sha256 = hashlib.sha256(path.read_bytes()).hexdigest()
    log.event(
        "remote-qualification",
        path=relative_or_absolute(root, path),
        sha256=aggregate_sha256,
        gate_count=len(expected_gates),
        fresh_count=aggregate["fresh_count"],
        reused_count=aggregate["reused_count"],
    )
    return {
        "mode": "remote-release",
        "profile": profile,
        "disposition": "RELEASE-CANDIDATE",
        "strict_automated_status": "PASS",
        "version": version,
        "git_commit": head,
        "aggregate_path": relative_or_absolute(root, path),
        "aggregate_sha256": aggregate_sha256,
        "catalog_sha256": expected_catalog_hash,
        "gate_count": len(expected_gates),
        "fresh_count": aggregate["fresh_count"],
        "reused_count": aggregate["reused_count"],
    }


def verify(
    root: Path,
    version: str,
    beta_report_root: str | None,
    beta_exception_attestation: str | None,
    beta_carry_forward_attestation: str | None,
    targeted_delta_attestation: str | None,
    remote_qualification: str | None,
    qualified_head: str | None = None,
) -> None:
    if qualified_head is not None and remote_qualification is None:
        raise ReleaseError(
            "--qualified-head requires an exact --remote-qualification aggregate"
        )
    head = ensure_release_state(
        root,
        version,
        require_no_tag=True,
        qualified_head=qualified_head,
    )
    packages, ordered = validate_workspace(root, version, locked=True)
    log = ReleaseLog(root, version, "verify")
    log.event("start", operation="verify", version=version, git_commit=head)
    if targeted_delta_attestation and (
        beta_report_root
        or beta_exception_attestation
        or beta_carry_forward_attestation
    ):
        raise ReleaseError(
            "--targeted-delta-attestation is mutually exclusive with beta "
            "reporting and exception inputs"
        )

    workspace_check = [
        "cargo",
        "check",
        "--workspace",
        "--all-targets",
        "--locked",
    ]
    named_commands: list[tuple[str, list[str]]]
    if remote_qualification:
        beta_qualification = verify_remote_qualification(
            root, version, head, remote_qualification, log
        )
        named_commands = []
        verification_scope = {
            "mode": "remote-release",
            "workspace_manifest": "PASS",
            "workspace_compile": "PASS-REMOTE",
            "workspace_tests": "PASS-REMOTE",
            "workspace_doctests": "PASS-REMOTE",
            "beta_suite": "REPLACED-BY-REMOTE-GATES",
            "targeted_commands": [],
            "postgresql_evidence": None,
            "package_file_manifests": "PASS",
            "package_archives": "VERIFIED-WHEN-REGISTRY-RESOLVABLE",
        }
    elif targeted_delta_attestation:
        beta_qualification, named_commands = verify_targeted_delta_attestation(
            root,
            version,
            head,
            targeted_delta_attestation,
            log,
        )
        verification_scope = {
            "mode": "targeted-delta",
            "workspace_manifest": "PASS",
            "workspace_compile": "PASS",
            "workspace_tests": "NOT-RERUN",
            "workspace_doctests": "NOT-RERUN",
            "beta_suite": "NOT-RERUN",
            "targeted_commands": [
                {"name": name, "argv": argv, "exit_status": 0}
                for name, argv in named_commands
            ],
            "postgresql_evidence": beta_qualification["postgresql"],
            "package_file_manifests": "PASS",
            "package_archives": "VERIFIED-WHEN-REGISTRY-RESOLVABLE",
        }
    else:
        beta_qualification = verify_beta_reporting(
            root,
            version,
            beta_report_root,
            beta_exception_attestation,
            beta_carry_forward_attestation,
            log,
        )
        named_commands = [
            ("workspace-lib-tests", ["cargo", "test", "--workspace", "--lib", "--locked"]),
            (
                "workspace-target-tests",
                [
                    "cargo",
                    "test",
                    "--workspace",
                    "--bins",
                    "--examples",
                    "--tests",
                    "--locked",
                ],
            ),
            (
                "workspace-doctests",
                ["cargo", "test", "--workspace", "--doc", "--locked"],
            ),
        ]
        verification_scope = {
            "mode": "full",
            "workspace_manifest": "PASS",
            "workspace_compile": "PASS",
            "workspace_tests": "PASS",
            "workspace_doctests": "PASS",
            "beta_suite": (
                "PASS"
                if beta_qualification["mode"] == "strict"
                else (
                    "OWNER-APPROVED-CARRY-FORWARD"
                    if beta_qualification["mode"]
                    == "owner-approved-carry-forward"
                    else "OWNER-APPROVED-EXCEPTION"
                )
            ),
            "targeted_commands": [],
            "postgresql_evidence": None,
            "package_file_manifests": "PASS",
            "package_archives": "VERIFIED-WHEN-REGISTRY-RESOLVABLE",
        }

    log.command(workspace_check, root)
    for name, command in named_commands:
        log.message(f"== verification command: {name}")
        log.event("named-verification-command", name=name, argv=command)
        log.command(command, root)
    package_hashes: dict[str, str] = {}
    package_file_hashes: dict[str, str] = {}
    visibility_cache: dict[str, bool] = {}

    def registry_visible(name: str) -> bool:
        if name not in visibility_cache:
            visibility_cache[name] = crates_io_version(name, version) is not None
        return visibility_cache[name]

    for index, name in enumerate(ordered, 1):
        log.message(f"== package {index}/{len(ordered)}: {name}")
        _, package_file_hashes[name] = package_file_manifest(
            root, name, version, log
        )
        dependencies = internal_dependencies(packages[name], set(packages))
        unresolved = sorted(
            dependency
            for dependency in dependencies
            if not registry_visible(dependency)
        )
        if unresolved:
            log.message(
                "archive deferred until target-version dependencies are visible: "
                + ", ".join(unresolved)
            )
            log.event(
                "package-archive-deferred",
                crate=name,
                dependencies=unresolved,
            )
            continue
        _, package_hashes[name] = package_artifact(root, name, version, log)
    write_verification_receipt(
        root,
        version,
        head,
        ordered,
        log,
        package_hashes,
        package_file_hashes,
        beta_qualification,
        verification_scope,
    )
    log.event("complete", operation="verify", package_count=len(packages))
    log.message(f"verified {len(packages)} packages at {version}")


def read_verification_receipt(
    root: Path, version: str, head: str, ordered: list[str]
) -> dict[str, Any]:
    path = root / "target/release-logs" / version / "verification.json"
    if not path.is_file():
        raise ReleaseError(f"missing verification receipt: {path}")
    receipt = json.loads(path.read_text())
    file_hashes = receipt.get("package_file_manifest_sha256")
    package_hashes = receipt.get("package_sha256")
    qualification = receipt.get("beta_qualification")
    scope = receipt.get("verification_scope")
    qualification_mode = (
        qualification.get("mode") if isinstance(qualification, dict) else None
    )
    scope_mode = scope.get("mode") if isinstance(scope, dict) else None
    common_scope = (
        isinstance(scope, dict)
        and scope.get("workspace_manifest") == "PASS"
        and scope.get("workspace_compile") in {"PASS", "PASS-REMOTE"}
        and scope.get("package_file_manifests") == "PASS"
        and scope.get("package_archives")
        == "VERIFIED-WHEN-REGISTRY-RESOLVABLE"
    )
    full_scope = (
        scope_mode == "full"
        and qualification_mode
        in {
            "strict",
            "owner-approved-exception",
            "owner-approved-carry-forward",
        }
        and scope.get("workspace_tests") == "PASS"
        and scope.get("workspace_doctests") == "PASS"
        and scope.get("beta_suite")
        in {
            "PASS",
            "OWNER-APPROVED-EXCEPTION",
            "OWNER-APPROVED-CARRY-FORWARD",
        }
        and scope.get("targeted_commands") == []
        and scope.get("postgresql_evidence") is None
    ) if isinstance(scope, dict) else False
    carry_forward_qualification = (
        qualification_mode == "owner-approved-carry-forward"
        and qualification.get("disposition")
        == "OWNER-APPROVED-CARRY-FORWARD"
        and qualification.get("strict_automated_status") == "NOT-RERUN"
        and qualification.get("current_workspace_verification") == "PASS"
        and isinstance(qualification.get("inherited_beta_background"), dict)
        and qualification["inherited_beta_background"].get("version") == "0.3.2"
        and qualification["inherited_beta_background"].get("disposition")
        == "APPROVED-WITH-EXCEPTION"
        and qualification["inherited_beta_background"].get(
            "strict_automated_status"
        )
        == "NON-RC"
        and isinstance(qualification.get("current_canonical_2k"), dict)
        and qualification["current_canonical_2k"].get("status") == "PASS"
        and isinstance(qualification.get("attestation_sha256"), str)
        and re.fullmatch(
            r"[0-9a-f]{64}", qualification["attestation_sha256"]
        )
        is not None
    ) if isinstance(qualification, dict) else False
    carry_forward_attestation_current = True
    if qualification_mode == "owner-approved-carry-forward":
        carry_forward_attestation_current = False
        attestation_value = qualification.get("attestation_path")
        if isinstance(attestation_value, str) and attestation_value:
            attestation = Path(attestation_value)
            if not attestation.is_absolute():
                attestation = root / attestation
            if (
                attestation.is_file()
                and hashlib.sha256(attestation.read_bytes()).hexdigest()
                == qualification.get("attestation_sha256")
            ):
                verifier = root / "scripts/release_carry_forward_attestation.py"
                verified = run(
                    [
                        sys.executable,
                        str(verifier),
                        "verify",
                        "--attestation",
                        str(attestation),
                        "--version",
                        version,
                    ],
                    cwd=root,
                    check=False,
                )
                carry_forward_attestation_current = verified.returncode == 0
    targeted_commands = (
        scope.get("targeted_commands") if isinstance(scope, dict) else None
    )
    targeted_command_shape = (
        isinstance(targeted_commands, list)
        and targeted_commands
        == [
            {"name": name, "argv": list(argv), "exit_status": 0}
            for name, argv in TARGETED_DELTA_COMMANDS
        ]
    )
    postgres_evidence = (
        scope.get("postgresql_evidence") if isinstance(scope, dict) else None
    )
    targeted_scope = (
        scope_mode == "targeted-delta"
        and qualification_mode == "targeted-delta"
        and qualification.get("disposition") == "APPROVED-TARGETED-DELTA"
        and qualification.get("strict_automated_status") == "NOT-RERUN"
        and qualification.get("workspace_test_status") == "TARGETED-ONLY"
        and isinstance(qualification.get("base_commit"), str)
        and COMMIT_SHA.fullmatch(qualification["base_commit"]) is not None
        and qualification.get("vcon_schema_commit") == VCON_SCHEMA_COMMIT
        and isinstance(qualification.get("changed_paths"), list)
        and qualification["changed_paths"]
        == sorted(set(qualification["changed_paths"]))
        and all(
            isinstance(path, str) and targeted_delta_path_allowed(path)
            for path in qualification["changed_paths"]
        )
        and isinstance(qualification.get("changed_path_count"), int)
        and qualification.get("changed_path_count")
        == len(qualification["changed_paths"])
        and qualification.get("changed_path_count", 0) > 0
        and qualification.get("targeted_command_count")
        == len(TARGETED_DELTA_COMMANDS)
        and isinstance(qualification.get("attestation_sha256"), str)
        and re.fullmatch(
            r"[0-9a-f]{64}", qualification["attestation_sha256"]
        )
        is not None
        and scope.get("workspace_tests") == "NOT-RERUN"
        and scope.get("workspace_doctests") == "NOT-RERUN"
        and scope.get("beta_suite") == "NOT-RERUN"
        and targeted_command_shape
        and isinstance(postgres_evidence, dict)
        and postgres_evidence.get("status") == "ATTESTED-PASS"
        and postgres_evidence.get("live_database") is True
        and postgres_evidence.get("ephemeral_database") is True
        and isinstance(postgres_evidence.get("server_version"), str)
        and bool(postgres_evidence["server_version"].strip())
        and isinstance(postgres_evidence.get("environment"), dict)
        and set(postgres_evidence["environment"])
        == {"provider", "image", "database", "run_id"}
        and all(
            isinstance(postgres_evidence["environment"].get(field), str)
            and bool(postgres_evidence["environment"][field].strip())
            for field in ("provider", "image", "database", "run_id")
        )
        and isinstance(postgres_evidence.get("recorded_at"), str)
        and postgres_evidence.get("command") == list(TARGETED_POSTGRES_COMMAND)
        and isinstance(postgres_evidence.get("evidence_sha256"), str)
        and re.fullmatch(
            r"[0-9a-f]{64}", postgres_evidence["evidence_sha256"]
        )
        is not None
        and qualification.get("postgresql") == postgres_evidence
    ) if isinstance(scope, dict) and isinstance(qualification, dict) else False
    remote_aggregate_current = False
    if qualification_mode == "remote-release" and isinstance(qualification, dict):
        aggregate_value = qualification.get("aggregate_path")
        if isinstance(aggregate_value, str) and aggregate_value:
            aggregate_path = Path(aggregate_value)
            if not aggregate_path.is_absolute():
                aggregate_path = root / aggregate_path
            remote_aggregate_current = (
                aggregate_path.is_file()
                and hashlib.sha256(aggregate_path.read_bytes()).hexdigest()
                == qualification.get("aggregate_sha256")
            )
    remote_scope = (
        scope_mode == "remote-release"
        and qualification_mode == "remote-release"
        and qualification.get("disposition") == "RELEASE-CANDIDATE"
        and qualification.get("strict_automated_status") == "PASS"
        and qualification.get("git_commit") == head
        and isinstance(qualification.get("gate_count"), int)
        and qualification.get("gate_count", 0) > 44
        and qualification.get("fresh_count", 0) >= 4
        and qualification.get("fresh_count", 0)
        + qualification.get("reused_count", 0)
        == qualification.get("gate_count")
        and remote_aggregate_current
        and scope.get("workspace_tests") == "PASS-REMOTE"
        and scope.get("workspace_doctests") == "PASS-REMOTE"
        and scope.get("beta_suite") == "REPLACED-BY-REMOTE-GATES"
        and scope.get("targeted_commands") == []
        and scope.get("postgresql_evidence") is None
    ) if isinstance(scope, dict) and isinstance(qualification, dict) else False
    expected = (
        receipt.get("schema") == VERIFICATION_RECEIPT_SCHEMA
        and receipt.get("version") == version
        and receipt.get("git_commit") == head
        and receipt.get("ordered_packages") == ordered
        and receipt.get("package_count") == len(ordered)
        and isinstance(file_hashes, dict)
        and set(file_hashes) == set(ordered)
        and isinstance(package_hashes, dict)
        and set(package_hashes) <= set(ordered)
        and common_scope
        and (full_scope or targeted_scope or remote_scope)
        and (
            qualification_mode != "owner-approved-carry-forward"
            or (
                carry_forward_qualification
                and carry_forward_attestation_current
            )
        )
    )
    if not expected:
        raise ReleaseError("verification receipt does not match this release commit")
    return receipt


def file_sha256(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def package_release(
    root: Path,
    version: str,
    *,
    qualified_head: str | None,
    output: Path,
) -> None:
    """Package and build-verify every crate once, for the protected publish.

    One `cargo package` invocation over every publishable package uses
    Cargo's local registry overlay, so dependents package against the
    target-version archives of their workspace dependencies before any of
    them is on crates.io. The archives, their SHA-256 and the topological
    levels go to `output`; `publish --execute --packages output` uploads
    exactly these bytes and nothing it has not seen here.

    Full release profiles build archives in the `package.archives` gate and
    reuse that evidence by version-normalized inputs. The patch-smoke profile
    omits that gate, so this invocation must build-verify its archives before
    any bytes become available to the protected upload job.
    """

    head = ensure_release_state(
        root, version, require_no_tag=True, qualified_head=qualified_head
    )
    packages, ordered = validate_workspace(root, version, locked=True)
    receipt = read_verification_receipt(root, version, head, ordered)
    log = ReleaseLog(root, version, "package")
    log.event("start", operation="package", version=version, git_commit=head)
    verify_archives = (
        receipt.get("beta_qualification", {}).get("profile") == "release-patch-smoke"
    )
    log.command(
        [
            "cargo",
            "package",
            "--locked",
            *([] if verify_archives else ["--no-verify"]),
            *[arg for name in ordered for arg in ("-p", name)],
        ],
        root,
    )
    if SIP_POLICY_PACKAGE in ordered:
        archive = root / "target/package" / f"{SIP_POLICY_PACKAGE}-{version}.crate"
        log.command(sip_policy_archive_check(archive), root)

    output.mkdir(parents=True, exist_ok=True)
    hashes: dict[str, str] = {}
    pre_verified = receipt.get("package_sha256") or {}
    for name in ordered:
        artifact = root / "target/package" / f"{name}-{version}.crate"
        if not artifact.is_file():
            raise ReleaseError(f"cargo package did not create {artifact}")
        digest = file_sha256(artifact)
        if name in pre_verified and pre_verified[name] != digest:
            raise ReleaseError(
                f"package {name} differs from its verified archive "
                f"({pre_verified[name]} != {digest})"
            )
        shutil.copy2(artifact, output / artifact.name)
        hashes[name] = digest
        log.event("package", crate=name, version=version, sha256=digest)
    verification = root / "target/release-logs" / version / "verification.json"
    shutil.copy2(verification, output / "verification.json")
    manifest = {
        "schema": PACKAGE_MANIFEST_SCHEMA,
        "version": version,
        "git_commit": head,
        "ordered_packages": ordered,
        "levels": topological_levels(packages),
        "package_sha256": hashes,
        "package_file_manifest_sha256": receipt["package_file_manifest_sha256"],
        "verification_receipt_sha256": file_sha256(verification),
        "packaged_at": utc_now(),
    }
    write_atomic(
        output / PACKAGE_MANIFEST_NAME,
        (json.dumps(manifest, indent=2, sort_keys=True) + "\n").encode(),
    )
    (output / "SHA256SUMS").write_text(
        "".join(f"{hashes[name]}  {name}-{version}.crate\n" for name in ordered)
    )
    log.event("complete", operation="package", package_count=len(ordered))
    log.message(
        f"packaged and verified {len(ordered)} crates at {version} in "
        f"{len(manifest['levels'])} topological levels"
    )


def package_check(root: Path) -> None:
    """Build every publishable crate from its packaged archive (a release gate).

    The archives are verified against Cargo's local registry overlay, so the
    check needs nothing on crates.io and runs on any qualification candidate.
    It catches files a package forgets to include, which building from the
    source tree cannot.
    """

    packages = publishable_packages(cargo_metadata(root, locked=True))
    ordered = topological_order(packages)
    run(
        ["cargo", "package", "--locked", *[arg for name in ordered for arg in ("-p", name)]],
        cwd=root,
        capture=False,
    )
    if SIP_POLICY_PACKAGE in packages:
        version = packages[SIP_POLICY_PACKAGE]["version"]
        archive = root / "target/package" / f"{SIP_POLICY_PACKAGE}-{version}.crate"
        run(sip_policy_archive_check(archive), cwd=root, capture=False)
    print(f"packaged and build-verified {len(ordered)} crates from their archives")


def load_package_manifest(
    root: Path,
    packages_dir: Path,
    version: str,
    head: str,
    ordered: list[str],
) -> dict[str, Any]:
    """Load the dry run's archives and refuse anything that does not match."""

    manifest = load_json_object(packages_dir / PACKAGE_MANIFEST_NAME, "release package manifest")
    hashes = manifest.get("package_sha256")
    levels = manifest.get("levels")
    if not (
        manifest.get("schema") == PACKAGE_MANIFEST_SCHEMA
        and manifest.get("version") == version
        and manifest.get("git_commit") == head
        and manifest.get("ordered_packages") == ordered
        and isinstance(hashes, dict)
        and set(hashes) == set(ordered)
        and isinstance(levels, list)
        and sorted(name for level in levels for name in level) == sorted(ordered)
    ):
        raise ReleaseError("packaged archives do not belong to this release commit")
    for name in ordered:
        archive = packages_dir / f"{name}-{version}.crate"
        if not archive.is_file() or file_sha256(archive) != hashes[name]:
            raise ReleaseError(f"packaged archive for {name} is missing or altered")
    return manifest


def install_packaged_verification(
    root: Path, version: str, packages_dir: Path
) -> None:
    """Use the dry run's verification receipt instead of verifying again."""

    manifest = load_json_object(packages_dir / PACKAGE_MANIFEST_NAME, "release package manifest")
    source = packages_dir / "verification.json"
    if not source.is_file() or file_sha256(source) != manifest.get("verification_receipt_sha256"):
        raise ReleaseError("packaged verification receipt is missing or altered")
    destination = root / "target/release-logs" / version / "verification.json"
    destination.parent.mkdir(parents=True, exist_ok=True)
    if destination.is_file() and file_sha256(destination) != file_sha256(source):
        raise ReleaseError("a different verification receipt already exists for this version")
    shutil.copy2(source, destination)


def cargo_publish(root: Path, name: str, log: ReleaseLog) -> None:
    """Upload one crate without rebuilding it, backing off on rate limits."""

    argv = ["cargo", "publish", "-p", name, "--locked", "--no-verify", "--registry", "crates-io"]
    for attempt in range(1, PUBLISH_RETRY_ATTEMPTS + 1):
        log.message(f"$ {' '.join(argv)}")
        log.event("command", argv=argv, attempt=attempt)
        completed = subprocess.run(
            argv, cwd=root, text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, check=False
        )
        output = completed.stdout or ""
        log.message(output.rstrip())
        log.event("command-result", argv=argv, exit_status=completed.returncode, attempt=attempt)
        if completed.returncode == 0:
            return
        if attempt < PUBLISH_RETRY_ATTEMPTS and any(
            marker in output.lower() for marker in RATE_LIMIT_MARKERS
        ):
            delay = min(600, 60 * attempt)
            log.message(f"crates.io rate limit for {name}; retrying in {delay} s")
            time.sleep(delay)
            continue
        raise ReleaseError(f"command failed ({completed.returncode}): {' '.join(argv)}")


def publish_packaged_level(
    root: Path,
    version: str,
    level: list[str],
    hashes: dict[str, str],
    log: ReleaseLog,
    jobs: int,
) -> None:
    """Publish one topological level concurrently and wait for all of it."""

    def publish_one(name: str) -> None:
        expected = hashes[name]
        remote = crates_io_version(name, version)
        if remote is not None:
            assert_existing_checksum(name, version, expected, remote)
            log.message(f"resume: verified existing {name}@{version}")
            log.event("resume", crate=name, version=version, sha256=expected)
            return
        # Packaging is deterministic: re-creating the archive now must give
        # the dry run's bytes, or nothing is uploaded.
        _, local = package_artifact(root, name, version, log)
        if local != expected:
            raise ReleaseError(
                f"{name} would not publish the dry-run archive ({expected} != {local})"
            )
        cargo_publish(root, name, log)
        wait_for_version(
            name,
            version,
            local_sha256=expected,
            poll_seconds=int(os.environ.get("RVOIP_RELEASE_POLL_SECONDS", DEFAULT_POLL_SECONDS)),
            timeout_seconds=int(
                os.environ.get("RVOIP_RELEASE_TIMEOUT_SECONDS", DEFAULT_TIMEOUT_SECONDS)
            ),
            log=log,
        )

    with concurrent.futures.ThreadPoolExecutor(max_workers=max(1, min(jobs, len(level)))) as pool:
        futures = {pool.submit(publish_one, name): name for name in level}
        errors = []
        for future in concurrent.futures.as_completed(futures):
            try:
                future.result()
            except ReleaseError as error:
                errors.append(f"{futures[future]}: {error}")
    if errors:
        raise ReleaseError("publication failed: " + "; ".join(sorted(errors)))


def assert_existing_checksum(
    name: str, version: str, local_sha256: str, remote: dict[str, Any]
) -> None:
    remote_checksum = remote.get("checksum")
    if not isinstance(remote_checksum, str) or remote_checksum != local_sha256:
        raise ReleaseError(
            f"{name}@{version} already exists but checksum differs "
            f"(local {local_sha256}, crates.io {remote_checksum})"
        )


def wait_for_version(
    name: str,
    version: str,
    *,
    local_sha256: str,
    poll_seconds: int,
    timeout_seconds: int,
    log: ReleaseLog,
) -> None:
    deadline = time.monotonic() + timeout_seconds
    while True:
        remote = crates_io_version(name, version)
        if remote is not None:
            assert_existing_checksum(name, version, local_sha256, remote)
            log.event(
                "visible",
                crate=name,
                version=version,
                sha256=remote.get("checksum"),
            )
            return
        if time.monotonic() >= deadline:
            raise ReleaseError(
                f"{name}@{version} was not visible within {timeout_seconds} seconds"
            )
        time.sleep(poll_seconds)


def crates_io_exists(name: str) -> bool:
    url = f"https://crates.io/api/v1/crates/{name}"
    request = urllib.request.Request(url, headers={"User-Agent": USER_AGENT})
    try:
        with urllib.request.urlopen(request, timeout=20):
            return True
    except urllib.error.HTTPError as error:
        if error.code == 404:
            return False
        raise ReleaseError(f"crates.io returned HTTP {error.code} for {name}")
    except Exception as error:
        raise ReleaseError(f"crates.io lookup failed for {name}: {error}")


def credential_preflight(root: Path, ordered: list[str], log: ReleaseLog) -> None:
    # `cargo owner --list` 404s for a crate that has never been published, so
    # probe the first crate crates.io already knows. A release that adds a new
    # crate at the bottom of the graph (rvoip-audio-send-queue in 0.3.11) must
    # not fail its credential check before the first upload.
    probe = next((name for name in ordered if crates_io_exists(name)), None)
    if probe is None:
        raise ReleaseError(
            "no workspace crate exists on crates.io to probe publish credentials"
        )
    log.command(
        ["cargo", "owner", "--list", probe, "--registry", "crates-io"],
        root,
    )


def publish(
    root: Path,
    version: str,
    *,
    execute: bool,
    qualified_head: str | None = None,
    packages_dir: Path | None = None,
    jobs: int = DEFAULT_PUBLISH_JOBS,
) -> None:
    head = ensure_release_state(
        root,
        version,
        require_no_tag=True,
        qualified_head=qualified_head,
    )
    packages, ordered = validate_workspace(root, version, locked=True)
    if execute:
        validate_release_notes_final(root, version)
        if packages_dir is None:
            raise ReleaseError(
                "--execute publishes only archives a dry run packaged and verified; "
                "pass --packages from `release.py package`"
            )
    if packages_dir is not None:
        install_packaged_verification(root, version, packages_dir)
    receipt = read_verification_receipt(root, version, head, ordered)
    if qualified_head is not None:
        qualification = receipt.get("beta_qualification")
        if (
            not isinstance(qualification, dict)
            or qualification.get("mode") != "remote-release"
            or qualification.get("git_commit") != qualified_head
        ):
            raise ReleaseError(
                "qualified ancestor publication requires matching remote-release evidence"
            )
    verified_hashes = receipt.get("package_sha256")
    verified_file_hashes = receipt.get("package_file_manifest_sha256")
    if (
        not isinstance(verified_hashes, dict)
        or not isinstance(verified_file_hashes, dict)
        or set(verified_hashes) > set(ordered)
        or set(verified_file_hashes) != set(ordered)
    ):
        raise ReleaseError("verification receipt lacks valid package evidence")
    log = ReleaseLog(root, version, "publish" if execute else "dry-run")
    log.event(
        "start",
        operation="publish",
        mode="execute" if execute else "dry-run",
        version=version,
        git_commit=head,
    )
    if packages_dir is not None:
        manifest = load_package_manifest(root, packages_dir, version, head, ordered)
        if manifest["package_file_manifest_sha256"] != verified_file_hashes:
            raise ReleaseError("packaged file manifests differ from verification")
        levels = manifest["levels"]
        for number, level in enumerate(levels, 1):
            log.message(f"level {number}/{len(levels)}: {', '.join(level)}")
        if not execute:
            log.message(f"publication plan: {len(ordered)} crates in {len(levels)} levels")
            return
        credential_preflight(root, ordered, log)
        published: set[str] = set()
        for number, level in enumerate(levels, 1):
            missing = sorted(
                {
                    dependency
                    for name in level
                    for dependency in internal_dependencies(packages[name], set(packages))
                }
                - published
            )
            if missing:
                raise ReleaseError(f"topological publish invariant failed: {missing}")
            log.message(f"== level {number}/{len(levels)}: {', '.join(level)}")
            publish_packaged_level(
                root, version, level, manifest["package_sha256"], log, jobs
            )
            published.update(level)
        log.event(
            "complete",
            operation="publish",
            mode="execute",
            package_count=len(ordered),
            visible_count=len(published),
        )
        log.message(f"published and verified all {len(ordered)} packages at {version}")
        return
    visible: set[str] = set()
    for index, name in enumerate(ordered, 1):
        log.message(f"== {index}/{len(ordered)} {name}@{version}")
        _, file_manifest_sha256 = package_file_manifest(
            root, name, version, log
        )
        if file_manifest_sha256 != verified_file_hashes[name]:
            raise ReleaseError(
                f"package file manifest for {name} differs from verification "
                f"({verified_file_hashes[name]} != {file_manifest_sha256})"
            )
        dependencies = internal_dependencies(packages[name], set(packages))
        missing_dependencies = sorted(dependencies - visible)
        if missing_dependencies and not execute:
            log.message(
                f"pending dry-run until these {version} dependencies are live: "
                + ", ".join(missing_dependencies)
            )
            log.event(
                "dry-run-pending",
                crate=name,
                dependencies=missing_dependencies,
            )
            continue
        if missing_dependencies:
            raise ReleaseError(
                f"topological publish invariant failed for {name}: "
                f"{missing_dependencies}"
            )
        _, local_sha256 = package_artifact(root, name, version, log)
        verified_sha256 = verified_hashes.get(name)
        if verified_sha256 is not None and local_sha256 != verified_sha256:
            raise ReleaseError(
                f"package {name} differs from its pre-publication verified artifact "
                f"({verified_sha256} != {local_sha256})"
            )
        remote = crates_io_version(name, version)
        if remote is not None:
            assert_existing_checksum(name, version, local_sha256, remote)
            visible.add(name)
            log.message(f"resume: verified existing {name}@{version}")
            log.event("resume", crate=name, version=version, sha256=local_sha256)
            continue
        log.command(
            [
                "cargo",
                "publish",
                "-p",
                name,
                "--locked",
                "--registry",
                "crates-io",
                "--dry-run",
            ],
            root,
        )
        if execute:
            log.command(
                [
                    "cargo",
                    "publish",
                    "-p",
                    name,
                    "--locked",
                    "--registry",
                    "crates-io",
                ],
                root,
            )
            wait_for_version(
                name,
                version,
                local_sha256=local_sha256,
                poll_seconds=int(
                    os.environ.get(
                        "RVOIP_RELEASE_POLL_SECONDS", DEFAULT_POLL_SECONDS
                    )
                ),
                timeout_seconds=int(
                    os.environ.get(
                        "RVOIP_RELEASE_TIMEOUT_SECONDS", DEFAULT_TIMEOUT_SECONDS
                    )
                ),
                log=log,
            )
            visible.add(name)
        else:
            log.event("dry-run-pass", crate=name, version=version)
    if execute and len(visible) != len(ordered):
        raise ReleaseError(
            f"only {len(visible)}/{len(ordered)} packages became visible"
        )
    log.event(
        "complete",
        operation="publish",
        mode="execute" if execute else "dry-run",
        package_count=len(ordered),
        visible_count=len(visible),
    )
    if execute:
        log.message(f"published and verified all {len(ordered)} packages at {version}")
    else:
        log.message(
            f"dry-run/package preflight complete for all {len(ordered)} packages"
        )


def parser() -> argparse.ArgumentParser:
    result = argparse.ArgumentParser(
        description="One release authority for every publishable rvoip crate."
    )
    commands = result.add_subparsers(dest="command", required=True)
    commands.add_parser("audit", help="read-only local/crates.io version audit")
    commands.add_parser(
        "package-check", help="build every crate from its packaged archive (release gate)"
    )
    notes = commands.add_parser(
        "notes-final", help="require final changelog and release notes on a version bump"
    )
    notes.add_argument("--version", help="defaults to the workspace version")
    notes.add_argument(
        "--if-version-changed-since",
        help="skip unless the workspace version differs from this revision",
    )
    for name in ("prepare", "verify", "package", "publish"):
        command = commands.add_parser(name)
        command.add_argument("--version", required=True)
        if name in ("verify", "package", "publish"):
            command.add_argument(
                "--qualified-head",
                default=os.environ.get("RVOIP_RELEASE_QUALIFIED_HEAD"),
                help=(
                    "allow an attested ancestor of origin/main as the exact "
                    "release checkout"
                ),
            )
        if name == "verify":
            report_group = command.add_mutually_exclusive_group()
            report_group.add_argument(
                "--beta-report-root",
                default=os.environ.get("RVOIP_BETA_REPORT_ROOT"),
            )
            report_group.add_argument(
                "--beta-exception-attestation",
                default=os.environ.get("RVOIP_BETA_EXCEPTION_ATTESTATION"),
            )
            report_group.add_argument(
                "--beta-carry-forward-attestation",
                default=os.environ.get("RVOIP_BETA_CARRY_FORWARD_ATTESTATION"),
            )
            report_group.add_argument(
                "--targeted-delta-attestation",
                default=os.environ.get("RVOIP_TARGETED_DELTA_ATTESTATION"),
            )
            report_group.add_argument(
                "--remote-qualification",
                default=os.environ.get("RVOIP_REMOTE_QUALIFICATION"),
            )
        if name == "package":
            command.add_argument(
                "--output",
                type=Path,
                required=True,
                help="directory for the archives, their SHA-256 and the publication plan",
            )
        if name == "publish":
            command.add_argument(
                "--execute",
                action="store_true",
                help="publish irreversibly; default is dry-run",
            )
            command.add_argument(
                "--packages",
                type=Path,
                help="archives from `release.py package`; required with --execute",
            )
            command.add_argument(
                "--jobs",
                type=int,
                default=DEFAULT_PUBLISH_JOBS,
                help="crates uploaded concurrently within one topological level",
            )
    return result


def main(argv: list[str] | None = None) -> int:
    args = parser().parse_args(argv)
    root = repository_root()
    try:
        if args.command == "audit":
            audit(root)
        elif args.command == "package-check":
            package_check(root)
        elif args.command == "notes-final":
            notes_final(root, args.version, args.if_version_changed_since)
        else:
            version = require_version(args.version)
            if args.command == "prepare":
                prepare(root, version)
            elif args.command == "verify":
                verify(
                    root,
                    version,
                    args.beta_report_root,
                    args.beta_exception_attestation,
                    args.beta_carry_forward_attestation,
                    args.targeted_delta_attestation,
                    args.remote_qualification,
                    args.qualified_head,
                )
            elif args.command == "package":
                package_release(
                    root,
                    version,
                    qualified_head=args.qualified_head,
                    output=args.output if args.output.is_absolute() else root / args.output,
                )
            elif args.command == "publish":
                packages_dir = args.packages
                if packages_dir is not None and not packages_dir.is_absolute():
                    packages_dir = root / packages_dir
                publish(
                    root,
                    version,
                    execute=args.execute,
                    qualified_head=args.qualified_head,
                    packages_dir=packages_dir,
                    jobs=args.jobs,
                )
    except ReleaseError as error:
        print(f"release: FAIL: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
