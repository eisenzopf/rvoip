#!/usr/bin/env python3
"""Run one versioned, local SIP policy baseline workload with five repeats."""

import argparse
import hashlib
import json
import math
import os
import platform
import re
import signal
import statistics
import subprocess
from pathlib import Path

SCENARIOS = {"udp": "perf_call_setup_cps", "tls": "perf_tls_overhead"}
LOAD = {
    "RVOIP_PERF_TARGET_CPS": "100",
    "RVOIP_PERF_RAMP_SECS": "2",
    "RVOIP_PERF_STEADY_SECS": "8",
    "RVOIP_PERF_COOLDOWN_SECS": "2",
    "RVOIP_PERF_CALL_TIMEOUT_SECS": "5",
}
UDP_CONFIG = {
    "RVOIP_PERF_PROFILE": "pbx-media-server",
    "RVOIP_PERF_CLIENT_PROFILE": "endpoint",
    "RVOIP_PERF_ALICE_SHARDS": "4",
    "RVOIP_PERF_WORKER_THREADS": "8",
    "RVOIP_PERF_MAX_IN_FLIGHT": "128",
    "RVOIP_PERF_MIN_ASR": "1",
    "RVOIP_PERF_REQUIRE_ZERO_ERRORS": "1",
}
MEASURED_RUNS = 5
EXPECTED_CALLS = 900
MEASURED_METRICS = (
    "achieved_cps",
    "setup_p50_ns",
    "setup_p99_ns",
    "avg_cpu_pct",
    "sampled_peak_rss_mb",
    "process_peak_rss_bytes",
)
SOURCE_FILES = (
    "crates/sip/rvoip-sip/tests/perf/perf_call_setup_cps.rs",
    "crates/sip/rvoip-sip/tests/perf/perf_tls_overhead.rs",
    "crates/sip/rvoip-sip/tests/perf/support/sip_policy_baseline.rs",
    "crates/sip/rvoip-sip/tests/perf/support/env.rs",
    "scripts/bench/sip_policy_baseline.py",
)


def digest(path):
    checksum = hashlib.sha256()
    with path.open("rb") as handle:
        for block in iter(lambda: handle.read(1024 * 1024), b""):
            checksum.update(block)
    return checksum.hexdigest()


def number(value):
    if type(value) in (int, float) and math.isfinite(value):
        return value
    return None


def process_rss_bytes(log):
    if platform.system() == "Darwin":
        match = re.search(r"^\s*(\d+)\s+maximum resident set size", log, re.M)
        return int(match[1]) if match else None
    match = re.search(r"^\s*Maximum resident set size \(kbytes\):\s*(\d+)", log, re.M)
    return int(match[1]) * 1024 if match else None


def collect_metrics(report, log):
    result = report["results"]
    resource = report["resources"]
    setup = report["latency_ns"]["setup_latency"]
    policy = report.get("diagnostics", {}).get("sip_policy_baseline", {})
    queue_samples = number(policy.get("transaction_dispatch_queue_samples"))
    return {
        "offered": result["calls_offered"],
        "successful": result["calls_succeeded"],
        "semantic_errors": sum(
            number(value) or 0 for value in result["errors"].values()
        ),
        "achieved_cps": number(result["achieved_cps"]),
        "setup_p50_ns": number(setup["p50"]),
        "setup_p99_ns": number(setup["p99"]),
        "avg_cpu_pct": number(resource["avg_cpu_pct"]),
        "sampled_peak_rss_mb": number(resource["peak_rss_mb"]),
        "process_peak_rss_bytes": process_rss_bytes(log),
        "transaction_dispatch_queue_samples": queue_samples,
        "transaction_dispatch_queue_depth_max": (
            number(policy.get("transaction_dispatch_queue_depth_max"))
            if queue_samples
            else None
        ),
        "allocation_total_blocks": number(policy.get("allocation_total_blocks")),
        "allocation_counter_kind": policy.get("allocation_counter_kind"),
        "transaction_dispatch_backpressure_samples": number(
            policy.get("transaction_dispatch_backpressure_samples")
        ),
        "udp_worker_queue_full": number(policy.get("udp_worker_queue_full")),
        "tls_verified_test_ca": result.get("tls_verified_test_ca"),
        "reported_allocator": report["environment"]["global_allocator"],
        "installed_policy": policy.get("installed_policy"),
        "saturated_telemetry": policy.get("saturated_telemetry"),
        "qualification_stress": policy.get("qualification_stress"),
    }


def check_report(report, metrics, args):
    environment = report["environment"]
    config = report.get("diagnostics", {}).get("effective_config", {})
    expected_load = {
        "target_cps": float(LOAD["RVOIP_PERF_TARGET_CPS"]),
        "ramp_secs": int(LOAD["RVOIP_PERF_RAMP_SECS"]),
        "steady_secs": int(LOAD["RVOIP_PERF_STEADY_SECS"]),
        "cooldown_secs": int(LOAD["RVOIP_PERF_COOLDOWN_SECS"]),
    }
    transport_ok = (
        config.get("profile") == UDP_CONFIG["RVOIP_PERF_PROFILE"]
        and config.get("client_profile") == UDP_CONFIG["RVOIP_PERF_CLIENT_PROFILE"]
        if args.transport == "udp"
        else metrics.get("tls_verified_test_ca") is True
    )
    installed_policy_ok = True
    if args.installed_policy:
        installed = metrics["installed_policy"] or {}
        installed_policy_ok = (
            (number(installed.get("evaluated")) or 0) >= EXPECTED_CALLS
            and installed.get("discarded") == 0
            and installed.get("would_discard") == 0
            and metrics["saturated_telemetry"] is None
            and metrics["qualification_stress"] is None
        )
    telemetry_ok = True
    if args.saturated_telemetry:
        telemetry = metrics["saturated_telemetry"] or {}
        offered = telemetry.get("offered", 0)
        telemetry_ok = (
            offered >= EXPECTED_CALLS
            and telemetry.get("sampled") == offered
            and telemetry.get("enqueued") == 1
            and telemetry.get("dropped_full") == offered - 1
            and telemetry.get("dropped_disconnected") == 0
        )
    stress_ok = True
    if args.qualification_stress:
        stress = metrics["qualification_stress"] or {}
        stress_ok = (
            stress.get("successful_reloads", 0) > 0
            and stress.get("reload_errors") == 0
            and stress.get("source_attempts", 0) > 64
            and 0 < stress.get("peak_tracked_sources", 0) <= 64
            and stress.get("source_saturation_count", 0) > 0
        )
    return (
        report["scenario"] == SCENARIOS[args.transport]
        and report["load"] == expected_load
        and environment["build_profile"] == "release"
        and environment["network_topology"] == "loopback"
        and set(environment["cargo_features"]) == set(args.features.split(","))
        and environment["global_allocator"]
        == ("system" if args.allocation_diagnostics else "mimalloc")
        and transport_ok
        and installed_policy_ok
        and telemetry_ok
        and stress_ok
    )


def source_provenance(repo, output):
    diff_path = output / "source.diff"
    diff_path.write_bytes(
        subprocess.check_output(["git", "diff", "--binary", "HEAD"], cwd=repo)
    )
    return {
        "git_status": subprocess.check_output(
            ["git", "status", "--porcelain=v1"], cwd=repo, text=True
        ),
        "tracked_diff": diff_path.name,
        "tracked_diff_sha256": digest(diff_path),
        "files_sha256": {name: digest(repo / name) for name in SOURCE_FILES},
    }


def run_trial(command, repo, env, log_path):
    with log_path.open("w") as log, subprocess.Popen(
        command,
        cwd=repo,
        env=env,
        stdout=log,
        stderr=subprocess.STDOUT,
        start_new_session=True,
    ) as process:
        try:
            return process.wait(timeout=90)
        except subprocess.TimeoutExpired:
            try:
                os.killpg(process.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            process.wait()
            log.write("Benchmark exceeded the 90-second per-run timeout.\n")
            return 124


def run_workload(args, repo, output):
    source = source_provenance(repo, output)
    scenario = SCENARIOS[args.transport]
    command = [
        str(args.binary.resolve(strict=True)),
        "--exact",
        scenario,
        "--nocapture",
    ]
    system = platform.system()
    if system == "Darwin":
        command = ["/usr/bin/time", "-l", *command]
    elif system == "Linux" and Path("/usr/bin/time").exists():
        command = ["/usr/bin/time", "-v", *command]

    settings = dict(LOAD)
    if args.transport == "udp":
        settings.update(UDP_CONFIG)
    settings.update(
        CARGO_MANIFEST_DIR=str(repo / "crates/sip/rvoip-sip"),
        RVOIP_PERF_BUILD_FEATURES=args.features,
        RVOIP_PERF_SIP_POLICY_BASELINE="1",
    )
    diagnostics = (
        args.diagnostics or args.allocation_diagnostics or args.saturated_telemetry
    )
    if diagnostics:
        settings["RVOIP_PERF_SIP_POLICY_DIAGNOSTICS"] = "1"
    if args.allocation_diagnostics:
        settings["RVOIP_PERF_SIP_POLICY_COUNT_ALLOCATIONS"] = "1"
    if args.installed_policy:
        settings["RVOIP_PERF_SIP_POLICY_INSTALLED"] = "1"
    if args.saturated_telemetry:
        settings["RVOIP_PERF_SIP_POLICY_TELEMETRY_SATURATED"] = "1"
    if args.qualification_stress:
        settings["RVOIP_PERF_SIP_POLICY_QUALIFICATION_STRESS"] = "1"
    base_env = {k: v for k, v in os.environ.items() if not k.startswith("RVOIP_PERF_")}
    runs = []
    for index in range(MEASURED_RUNS + 1):
        phase = "warmup" if index == 0 else "measured"
        directory = output / (phase if index == 0 else f"run-{index:02d}")
        directory.mkdir()
        run_env = dict(settings, RVOIP_PERF_OUTPUT_ROOT=str(directory))
        log_path = directory / "test.log"
        run_env["RVOIP_PERF_SOAK_RUN_DIR"] = str(directory)
        exit_code = run_trial(command, repo, base_env | run_env, log_path)
        report_path = directory / "perf-results" / f"{scenario}.json"
        report = json.loads(report_path.read_text()) if report_path.exists() else None
        metrics = (
            collect_metrics(report, log_path.read_text()) if report is not None else {}
        )
        profile_ok = report is not None and check_report(report, metrics, args)
        counts_ok = (
            metrics.get("offered") == EXPECTED_CALLS
            and metrics.get("successful") == EXPECTED_CALLS
            and metrics.get("semantic_errors") == 0
            and (args.transport == "udp" or metrics.get("tls_verified_test_ca") is True)
        )
        queue_ok = not diagnostics or (
            (metrics.get("transaction_dispatch_queue_samples") or 0) > 0
            and metrics.get("transaction_dispatch_queue_depth_max") is not None
            and metrics.get("transaction_dispatch_backpressure_samples") == 0
            and (args.transport == "tls" or metrics.get("udp_worker_queue_full") == 0)
        )
        allocations_ok = not args.allocation_diagnostics or (
            (metrics.get("allocation_total_blocks") or 0) > 0
            and metrics.get("reported_allocator") == "system"
            and metrics.get("allocation_counter_kind") == "rust-system"
        )
        required_ok = all((metrics.get(key) or 0) > 0 for key in MEASURED_METRICS)
        runs.append(
            {
                "iteration": index,
                "phase": phase,
                "environment": run_env,
                "exit_code": exit_code,
                "log": str(log_path.relative_to(output)),
                "report": str(report_path.relative_to(output)) if metrics else None,
                "report_sha256": digest(report_path) if metrics else None,
                "metrics": metrics,
                "workload_ok": exit_code == 0 and counts_ok,
                "profile_ok": profile_ok,
                "requested_metrics_ok": required_ok and queue_ok and allocations_ok,
            }
        )
        ok = all(
            runs[-1][key]
            for key in ("workload_ok", "profile_ok", "requested_metrics_ok")
        )
        print(f"{scenario} {phase} {index}: {'passed' if ok else 'failed'}", flush=True)

    measured = [run["metrics"] for run in runs if run["phase"] == "measured"]
    metrics = MEASURED_METRICS + (
        "transaction_dispatch_queue_samples",
        "transaction_dispatch_queue_depth_max",
        "allocation_total_blocks",
        "transaction_dispatch_backpressure_samples",
        "udp_worker_queue_full",
    )
    medians = {}
    for key in metrics:
        values = [run.get(key) for run in measured]
        medians[key] = (
            statistics.median(values)
            if all(value is not None for value in values)
            else None
        )

    return {
        "schema": "rvoip-sip-policy-baseline-v1",
        "workload": scenario,
        "transport": args.transport,
        "allocation_diagnostics": args.allocation_diagnostics,
        "queue_diagnostics_requested": diagnostics,
        "installed_policy_requested": args.installed_policy,
        "saturated_telemetry_requested": args.saturated_telemetry,
        "qualification_stress_requested": args.qualification_stress,
        "host": {
            "name": platform.node(),
            "os": platform.platform(),
            "machine": platform.machine(),
        },
        "commit": subprocess.check_output(
            ["git", "rev-parse", "HEAD"], cwd=repo, text=True
        ).strip(),
        "rustc": subprocess.check_output(
            ["rustc", "--version"], cwd=repo, text=True
        ).strip(),
        "command": command,
        "build_command": args.build_command,
        "binary_sha256": digest(args.binary),
        "source": source,
        "source_files_unchanged": source["files_sha256"]
        == {name: digest(repo / name) for name in SOURCE_FILES},
        "expected_calls": EXPECTED_CALLS,
        "runs": runs,
        "measured_medians": medians,
        "missing_medians": [key for key, value in medians.items() if value is None],
        "workload_ok": all(run["workload_ok"] for run in runs),
        "requested_metrics_ok": all(run["requested_metrics_ok"] for run in runs),
        "profile_ok": all(run["profile_ok"] for run in runs),
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("transport", choices=SCENARIOS)
    parser.add_argument(
        "--binary",
        type=Path,
        required=True,
        help="prebuilt optimized Cargo test executable",
    )
    parser.add_argument(
        "--out", type=Path, required=True, help="new evidence directory"
    )
    parser.add_argument(
        "--build-command", required=True, help="exact build command for provenance"
    )
    parser.add_argument("--features", default="perf-tests,dev-insecure-tls")
    parser.add_argument(
        "--allocation-diagnostics",
        action="store_true",
        help="require the test-only Rust system allocator counter",
    )
    parser.add_argument(
        "--diagnostics", action="store_true", help="enable transaction queue samples"
    )
    parser.add_argument(
        "--installed-policy",
        action="store_true",
        help="require the Observe ingress screen without telemetry or reload and churn stress",
    )
    parser.add_argument(
        "--saturated-telemetry",
        action="store_true",
        help="require an undrained, capacity-one policy telemetry detail queue",
    )
    parser.add_argument(
        "--qualification-stress",
        action="store_true",
        help="require a saturated telemetry queue, concurrent reloads and bounded local source churn",
    )
    args = parser.parse_args()
    if args.installed_policy and (
        args.saturated_telemetry or args.qualification_stress
    ):
        parser.error(
            "--installed-policy is a separate control from saturated telemetry or stress"
        )
    if args.qualification_stress:
        args.saturated_telemetry = True
    repo = Path(__file__).resolve().parents[2]
    output = args.out.resolve()
    output.mkdir(parents=True)
    summary = run_workload(args, repo, output)
    (output / "summary.json").write_text(json.dumps(summary, indent=2) + "\n")
    passed = all(
        summary[key]
        for key in (
            "workload_ok",
            "profile_ok",
            "requested_metrics_ok",
            "source_files_unchanged",
        )
    )
    return 0 if passed else 1


if __name__ == "__main__":
    raise SystemExit(main())
