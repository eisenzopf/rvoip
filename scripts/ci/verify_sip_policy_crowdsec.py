#!/usr/bin/env python3
"""Check the pinned CrowdSec scenario timelines without contacting a SIP peer."""

from __future__ import annotations

import argparse
from dataclasses import dataclass, field
from hashlib import sha256
import json
import os
from pathlib import Path
import subprocess
import sys
import tarfile
import tempfile

ROOT = Path(__file__).resolve().parents[2]
SCENARIOS = ROOT / "docs/sip/provenance/crowdsec"
TIMELINE = ROOT / "crates/sip/sip-policy/tests/fixtures/crowdsec_behavior_timeline.json"
UPSTREAM_GO_TEST = ROOT / "scripts/ci/fixtures/sip_policy_crowdsec_oracle_test.go"
ENGINE_COMMIT = "909b5157986a2b2c2163300fdaef5ed01289f7d2"
ENGINE_ARCHIVE_SHA256 = (
    "6a9219a2a2706e35b723750d581c697db54d32d1b3995216cc2838329e15f7dc"
)

GO_TEST = "TestRvoipPinnedAsteriskTimelines"

PINS = {
    "asterisk_bf.yaml": (
        "43bb0cfaf64bf6f4e2c3bcdb18d5791eae23443484838f79e8cb58d0d16b12a2",
        "crowdsec-asterisk-failed-auth-volume",
    ),
    "asterisk_user_enum.yaml": (
        "34f8b68ab93046c9b1b746d0c5ecf6b749ef0eaef2ce15234a92e08c52bd01e0",
        "crowdsec-asterisk-distinct-targets",
    ),
}


@dataclass(frozen=True)
class Scenario:
    rule_id: str
    capacity: int
    leak_ms: int
    suppression_ms: int
    distinct: bool


@dataclass
class Bucket:
    credit: int
    last_ms: int
    targets: set[str] = field(default_factory=set)


def duration_ms(value: str) -> int:
    unit = value[-1]
    return int(value[:-1]) * {"s": 1000, "m": 60_000}[unit]


def pinned_scenario(filename: str, digest: str, rule_id: str) -> Scenario:
    path = SCENARIOS / filename
    data = path.read_bytes()
    if sha256(data).hexdigest() != digest:
        raise ValueError(f"unexpected pinned CrowdSec scenario bytes: {filename}")

    # Only the top-level scalar directives of these two hash-pinned files
    # affect the fixture. The oracle needs no YAML library or arbitrary evaluator.
    scalars = dict(
        line.split(": ", 1)
        for line in data.decode().splitlines()
        if not line.startswith(" ") and ": " in line
    )
    if (
        scalars.get("type") != "leaky"
        or scalars.get("groupby") != "evt.Meta.source_ip"
        or scalars.get("filter") != "evt.Meta.log_type == 'asterisk_failed_auth'"
        or scalars.get("distinct") not in {None, "evt.Meta.target_user"}
    ):
        raise ValueError(f"scenario is outside the qualified event domain: {filename}")
    return Scenario(
        rule_id,
        int(scalars["capacity"]),
        duration_ms(scalars["leakspeed"]),
        duration_ms(scalars["blackhole"]),
        "distinct" in scalars,
    )


def model_alerts(scenarios: list[Scenario], events: list[dict]) -> list[dict]:
    # Every upstream fixture uses the same documentation-only source address.
    buckets: dict[str, Bucket] = {}
    suppressed_until: dict[str, int] = {}
    alerts = []
    for event in events:
        if event.get("outcome", "verified_failure") != "verified_failure":
            continue
        at_ms = event["at_ms"]
        for scenario in scenarios:
            # Credits are expressed in milliseconds, with one token per
            # leak interval. This keeps exact fake-clock boundary arithmetic.
            full = scenario.leak_ms * scenario.capacity
            rule_id = scenario.rule_id
            bucket = buckets.get(rule_id)
            if (
                bucket is None
                or at_ms - bucket.last_ms > (scenario.capacity + 1) * scenario.leak_ms
            ):
                bucket = buckets[rule_id] = Bucket(full, at_ms)
            if scenario.distinct:
                if event["target"] in bucket.targets:
                    continue
                bucket.targets.add(event["target"])
            bucket.credit = min(full, bucket.credit + at_ms - bucket.last_ms)
            bucket.last_ms = at_ms
            if bucket.credit >= scenario.leak_ms:
                bucket.credit -= scenario.leak_ms
                continue

            # A full bucket is replaced even when its overflow is blackholed.
            del buckets[rule_id]
            if at_ms >= suppressed_until.get(rule_id, 0):
                alerts.append({"rule_id": rule_id, "at_ms": at_ms})
                suppressed_until[rule_id] = at_ms + scenario.suppression_ms
    return alerts


def compare_timelines() -> None:
    fixture = json.loads(TIMELINE.read_bytes())
    if fixture["schema_version"] != 1 or not fixture["cases"]:
        raise ValueError("unsupported or empty SIP policy timeline fixture")
    scenarios = [pinned_scenario(name, *pin) for name, pin in PINS.items()]
    for case in fixture["cases"]:
        observed = model_alerts(scenarios, case["events"])
        if observed != case["upstream_alerts"]:
            raise ValueError(f"{case['name']}: upstream oracle produced {observed!r}")
        differs = observed != case["rvoip_alerts"]
        if differs != bool(case.get("difference")):
            raise ValueError(
                f"{case['name']}: expected every adaptation difference to be documented"
            )
        summary = ", ".join(f"{a['rule_id']}@{a['at_ms']}ms" for a in observed)
        print(f"{case['name']}: {summary or 'no alerts'}")
    print(f"Pinned CrowdSec scenario model verified {len(fixture['cases'])} timelines.")


def compare_real_engine(engine_dir: Path) -> None:
    engine_dir = engine_dir.resolve()
    with tempfile.TemporaryDirectory(prefix="sip-policy-crowdsec-") as work:
        overlay = Path(work) / "overlay.json"
        target = engine_dir / "pkg/leakybucket/rvoip_policy_oracle_test.go"
        overlay.write_text(
            json.dumps({"Replace": {str(target): str(UPSTREAM_GO_TEST)}}),
            encoding="utf-8",
        )
        run = subprocess.run(
            [
                "go",
                "test",
                "-json",
                "-overlay",
                str(overlay),
                "-count=1",
                "-run",
                f"^{GO_TEST}$",
                "./pkg/leakybucket",
            ],
            cwd=engine_dir,
            env={
                **os.environ,
                "GOPROXY": "off",
                "RVOIP_CROWDSEC_TIMELINE": str(TIMELINE),
                "RVOIP_CROWDSEC_SCENARIOS": str(SCENARIOS),
            },
            capture_output=True,
            text=True,
            check=False,
            timeout=300,
        )
    if run.stderr:
        print(run.stderr, file=sys.stderr, end="")
    passed = set()
    for line in run.stdout.splitlines():
        event = json.loads(line)
        if "Output" in event:
            print(event["Output"], end="")
        if event.get("Action") == "pass" and "Test" in event:
            passed.add(event["Test"])
    run.check_returncode()
    fixture = json.loads(TIMELINE.read_bytes())
    expected = {GO_TEST} | {f"{GO_TEST}/{case['name']}" for case in fixture["cases"]}
    if passed != expected:
        raise ValueError(
            f"CrowdSec replay test receipts differ: expected {sorted(expected)}, got {sorted(passed)}"
        )
    print(
        f"Pinned CrowdSec TimeMachine engine passed {len(expected) - 1} fixture subtests."
    )


def verify_engine_checkout(engine_dir: Path) -> None:
    prefix = ["git", "--no-optional-locks", "-C", str(engine_dir)]
    root = subprocess.check_output([*prefix, "rev-parse", "--show-toplevel"], text=True)
    commit = subprocess.check_output([*prefix, "rev-parse", "HEAD"], text=True)
    dirty = subprocess.check_output(
        [*prefix, "status", "--porcelain", "--untracked-files=all"], text=True
    )
    if (
        Path(root.strip()).resolve() != engine_dir
        or commit.strip() != ENGINE_COMMIT
        or dirty
    ):
        raise ValueError(f"expected a clean CrowdSec checkout at {ENGINE_COMMIT}")
    print(f"Verified official CrowdSec checkout at {ENGINE_COMMIT}.", flush=True)


def compare_engine_archive(path: Path) -> None:
    with path.open("rb") as source:
        actual = sha256(source.read()).hexdigest()
    if actual != ENGINE_ARCHIVE_SHA256:
        raise ValueError(
            f"expected official CrowdSec archive SHA-256 {ENGINE_ARCHIVE_SHA256}"
        )
    print(
        f"Verified official CrowdSec archive for {ENGINE_COMMIT}, SHA-256 {actual}.",
        flush=True,
    )
    with tempfile.TemporaryDirectory(prefix="sip-policy-crowdsec-engine-") as work:
        with tarfile.open(path, "r:gz") as archive:
            archive.extractall(work, filter="data")
        compare_real_engine(Path(work) / f"crowdsec-{ENGINE_COMMIT}")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    source = parser.add_mutually_exclusive_group()
    source.add_argument(
        "--engine-dir",
        type=Path,
        help=f"also run a clean local CrowdSec git checkout at {ENGINE_COMMIT}",
    )
    source.add_argument(
        "--engine-archive",
        type=Path,
        help=f"also run the pinned official CrowdSec source archive for {ENGINE_COMMIT}",
    )
    args = parser.parse_args()
    compare_timelines()
    if args.engine_dir:
        checkout = args.engine_dir.resolve()
        verify_engine_checkout(checkout)
        compare_real_engine(checkout)
    if args.engine_archive:
        compare_engine_archive(args.engine_archive.resolve())


if __name__ == "__main__":
    main()
