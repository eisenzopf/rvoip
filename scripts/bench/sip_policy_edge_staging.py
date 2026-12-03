#!/usr/bin/env python3
"""Qualify the local two-node Edge workload against the frozen UDP limits."""

import argparse
import json
import math
from pathlib import Path
import platform
import shutil
from statistics import median
import subprocess

from sip_policy_baseline import digest, process_rss_bytes

CALLS = 900
BASELINE_PATH = "docs/sip/sip-policy-baseline-v1.json"
REPORTED_FILES = (
    "examples/15-sip-policy/src/bin/policy-edge-load.rs",
    "examples/15-sip-policy/src/edge.rs",
    "examples/15-sip-policy/Cargo.toml",
    "examples/Cargo.lock",
    "crates/sip/sip-policy/src/pack.rs",
    "scripts/bench/sip_policy_edge_staging.py",
)


def frozen_limits(baseline):
    profiles = {
        profile["id"]: profile["measured_medians"] for profile in baseline["profiles"]
    }
    ordinary = profiles["udp-mimalloc-final"]
    allocation = profiles["udp-system-counting"]["allocation_total_blocks"] / CALLS
    p50 = ordinary["setup_p50_ns"]
    p99 = ordinary["setup_p99_ns"]
    cpu = ordinary["avg_cpu_pct"]
    rss = ordinary["process_peak_rss_bytes"]
    depth = ordinary["transaction_dispatch_queue_depth_max"]
    return {
        "achieved_cps": ordinary["achieved_cps"] * 0.95,
        "setup_p50_ns": p50 + max(p50 * 0.10, 100_000),
        "setup_p99_ns": p99 + max(p99 * 0.20, 250_000),
        "average_process_cpu_pct": cpu + max(cpu * 0.20, 5),
        "process_peak_rss_bytes": rss + max(rss * 0.10, 16 * 2**20),
        "transaction_dispatch_depth_max": depth + max(depth * 0.25, 2),
        "allocations_per_cycle": allocation + max(allocation * 0.05, 1),
    }


def valid_point(result, allocator):
    nodes = result["nodes"]
    return (
        result["schema"] == "rvoip-sip-policy-edge-load-v1"
        and result["allocator"] == allocator
        and result["valid"] is True
        and result["calls_offered"] == result["calls_completed"] == CALLS
        and result["protected_backend_arrivals"] == 0
        and result["active_dispatch_seconds"] >= 10
        and math.isclose(
            result["achieved_cps"], CALLS / result["active_dispatch_seconds"]
        )
        and 0 <= result["transaction_dispatch_depth_max"] < 256
        and result["transaction_dispatch_samples"] > 0
        and result["transaction_dispatch_backpressure"]
        == result["udp_worker_queue_full"]
        == 0
        and result["setup_p50_ns"] > 0
        and result["setup_p99_ns"] >= result["setup_p50_ns"]
        and result["average_process_cpu_pct"] > 0
        and len(nodes) == 2
        and all(
            node["scanner_revision"] == revision
            and node["route_revision"] == 1
            and node["scanner_mode"] == mode
            and node["route_mode"] == "enforce"
            and node["backend_invites"]
            == node["backend_acks"]
            == node["backend_byes"]
            == CALLS // 2
            and node["ingress_evaluated"] == CALLS // 2 * 3
            and node["ingress_discarded"] == node["ingress_would_discard"] == 0
            and node["detail_dropped_full"] > 0
            for node, (revision, mode) in zip(nodes, ((2, "enforce"), (1, "observe")))
        )
    )


def run_profile(repo, directory, binary, allocator, build_command, limits):
    directory.mkdir()
    # Darwin is the frozen local baseline host. Use the same OS high-water metric.
    command = ["/usr/bin/time", "-l", str(binary)]
    binary_hash = digest(binary)
    reports = []
    for index in range(6):
        phase = "warmup" if index == 0 else "measured"
        run = subprocess.run(
            command, cwd=repo, text=True, capture_output=True, timeout=45, check=False
        )
        report_path = directory / f"{index:02d}.json"
        log_path = directory / f"{index:02d}.log"
        report_path.write_text(run.stdout)
        log_path.write_text(run.stderr)
        if run.returncode != 0:
            raise RuntimeError(
                f"{allocator} {phase} {index}: process failed, see {log_path}"
            )
        report = json.loads(run.stdout)
        if not valid_point(report, allocator):
            raise RuntimeError(
                f"{allocator} {phase} {index}: SIP or queue oracle failed"
            )
        rss = process_rss_bytes(run.stderr)
        if rss is None or rss <= 0:
            raise RuntimeError(f"{allocator} {phase} {index}: missing process peak RSS")
        allocations = report["allocation_total_blocks"]
        if (allocator == "system") != (allocations is not None and allocations > 0):
            raise RuntimeError(
                f"{allocator} {phase} {index}: allocation counter mismatch"
            )
        reports.append(
            {
                "iteration": index,
                "phase": phase,
                "report": str(report_path.relative_to(directory.parent)),
                "report_sha256": digest(report_path),
                "log_sha256": digest(log_path),
                "metrics": {
                    **report,
                    "process_peak_rss_bytes": rss,
                    "allocations_per_cycle": (
                        allocations / CALLS if allocations is not None else None
                    ),
                },
            }
        )
        print(f"{allocator} {phase} {index} passed", flush=True)
    if digest(binary) != binary_hash:
        raise RuntimeError(f"{allocator}: executable changed during the run")
    measured = [report["metrics"] for report in reports[1:]]
    keys = [key for key in limits if measured[0][key] is not None]
    medians = {key: median(run[key] for run in measured) for key in keys}
    budget_keys = (
        ("transaction_dispatch_depth_max", "allocations_per_cycle")
        if allocator == "system"
        else tuple(key for key in limits if key != "allocations_per_cycle")
    )
    checks = {
        key: {
            "value": medians[key],
            "limit": limits[key],
            "passed": (
                medians[key] >= limits[key]
                if key == "achieved_cps"
                else medians[key] <= limits[key]
            ),
        }
        for key in budget_keys
    }
    return {
        "allocator": allocator,
        "command": command,
        "build_command": build_command,
        "binary_sha256": binary_hash,
        "medians": medians,
        "checks": checks,
        "runs": reports,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--mimalloc", required=True, type=Path)
    parser.add_argument("--system", required=True, type=Path)
    parser.add_argument("--mimalloc-build", required=True)
    parser.add_argument("--system-build", required=True)
    parser.add_argument("--out", required=True, type=Path)
    args = parser.parse_args()
    if platform.system() != "Darwin" or platform.machine() != "arm64":
        parser.error("the frozen Edge staging budgets use local Darwin arm64 results")
    repo = Path(__file__).resolve().parents[2]
    out = args.out.resolve()
    out.mkdir(parents=True, exist_ok=False)
    baseline_path = repo / BASELINE_PATH
    baseline = json.loads(baseline_path.read_text())
    rustc = shutil.which("rustc")
    cargo = shutil.which("cargo")
    report = {
        "schema": "rvoip-sip-policy-edge-staging-perf-v1",
        "host": {"platform": platform.platform(), "machine": platform.machine()},
        "rustc": subprocess.check_output([rustc, "--version"], text=True).strip(),
        "cargo": subprocess.check_output([cargo, "--version"], text=True).strip(),
        "source_base_commit": subprocess.check_output(
            ["git", "rev-parse", "HEAD"], cwd=repo, text=True
        ).strip(),
        "baseline_sha256": digest(baseline_path),
        "source_sha256": {name: digest(repo / name) for name in REPORTED_FILES},
        "topology": "two Edge nodes, public UDP caller, synthetic SIP backend in one process",
        "schedule": {
            "calls": CALLS,
            "peak_cps": 100,
            "ramp_seconds": 2,
            "steady_seconds": 8,
            "cooldown_seconds": 2,
        },
        "profiles": [],
    }
    for allocator, binary, build in (
        ("mimalloc", args.mimalloc, args.mimalloc_build),
        ("system", args.system, args.system_build),
    ):
        profile = run_profile(
            repo,
            out / allocator,
            binary.resolve(strict=True),
            allocator,
            build,
            frozen_limits(baseline),
        )
        if any(
            digest(repo / name) != hash_value
            for name, hash_value in report["source_sha256"].items()
        ):
            raise RuntimeError("workload source changed during the run")
        report["profiles"].append(profile)
        (out / "summary.json").write_text(json.dumps(report, indent=2) + "\n")
    passed = all(
        check["passed"]
        for profile in report["profiles"]
        for check in profile["checks"].values()
    )
    return 0 if passed else 1


if __name__ == "__main__":
    raise SystemExit(main())
