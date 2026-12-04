# SIP policy acceptance baseline

This document records item 1.2 for the SIP policy library. The [receive-path matrix](SIP_POLICY_RECEIVE_PATHS.md) records item 1.1 and the supported combinations used to choose the workload. The implementation branch starts at rvoip `743cb207e` (workspace version 0.5.2). Commit `6528bbabb` adds the receive-path fixtures without changing the runtime.

## Acceptance oracle

Run the versioned corpus once with the new policy absent. The corpus records baseline outcomes separately from policy expectations. Baseline responses come from the current SIP adapters and configured routing. Future policy assertions use the independently specified expected outcome, with wire responses and observed backend side effects as the oracle. A normal Digest challenge is a successful protocol step. A registration refresh must retain exactly one binding. Repeated INVITEs count wire receives separately from completed transactions.

Require zero denied known-good flows and zero unauthorized protected-route forwards using the explicit application route configuration. The [fixture manifest](../../crates/sip/rvoip-sip/tests/fixtures/sip_policy_acceptance_v1.json) contains eight UDP proxy cases and an authenticated REGISTER renewal. The existing proxy route rejects the protected destination with 404 and zero forwarded requests. The neighboring known-good dialog forwards INVITE, ACK and BYE. The recovery case sends eight OPTIONS requests. The renewal fixture observes two successful finals, the same Call-ID, an advanced CSeq and one refreshed binding. An anonymous route is tested independently of a protected route. Policy-specific scanner decisions are checked again after rule enforcement exists.

## Local benchmark qualification

Use the local Darwin arm64 host, identified as `Mac15,9` (16 logical CPUs, 128 GiB, macOS 27.0.1), with rustc and Cargo 1.95.0. Run one warmup followed by five measured runs per workload, sequentially under the same optimized build, feature set, worker settings, SIP transport setup and offered schedule. Keep the full report for each run and record the commit, exact command, environment, metric units and report SHA-256 in the summary. Derive limits from the five measured runs. Report the warmup separately.

Record completed calls per second, setup p50 and p99, average process CPU percentage, process peak RSS in MiB, transaction dispatch queue high-water count and allocation calls per completed cycle. If the benchmark reports process-wide CPU and RSS, include both in-process peers in the interpretation. Collect queue and allocation diagnostics in separate instrumented runs when instrumentation materially changes the clean workload. Use the same diagnostic settings in future comparisons. A missing measurement is an open gate for that metric.

The coordinator owns engineering limits and may update them with a new baseline and review. The verifier owns workload repeatability and measurement. Deployment owners set production capacity and latency targets for their own host and traffic. The local baseline is used to detect regressions on a comparable host and workload.

## Comparison thresholds

Let B be the median of the five baseline measurements for the same workload and instrumentation, and C the median of five candidate measurements. The tables below pin the measured values and concrete limits. At every measurement, enforce functional outcomes and check that the workload completed successfully.

| Metric | Candidate budget |
| --- | --- |
| Successful completed calls/sec | C ≥ 0.95 × B, with an identical offered schedule |
| Setup latency p50 | C ≤ B + max(10% × B, 0.10 ms) |
| Setup latency p99 | C ≤ B + max(20% × B, 0.25 ms) |
| Average CPU | C ≤ B + max(20% × B, 5 percentage points) |
| Peak RSS | C ≤ B + max(10% × B, 16 MiB) |
| Transaction dispatch queue high-water | C ≤ B + max(25% × B, 2 entries), below queue capacity, with zero queue drops |
| Allocation calls per cycle | C ≤ B + max(5% × B, 1 allocation) |
| Authorization errors and new denials on known-good cases | Zero |

A run that misses offered-load or semantic expectations is a failed run. Record it and investigate. Use the same workload and bounds when repeating a noisy run.

## Ordinary release results

The UDP workload connects four endpoint caller shards to the PBX-media-server recipe. The TLS workload connects a coordinator to a callback endpoint, verifies the server certificate and hostname with a generated test CA, and reuses connections as the current stack permits. The TLS workload verifies server identity. It uses no client certificate requirement.

Each process offers 900 calls at 100 peak CPS with a 2-second ramp, 8-second steady interval and 2-second cooldown. Reported throughput divides completed calls by active ramp plus steady duration. Each point passed all 900 calls with zero SIP call errors and zero transaction dispatch backpressure samples. Both peers use two dispatch workers and 256 entries per worker. Queue diagnostics measure the largest sampled remaining worker depth during dequeue. OS process peak RSS includes both co-located peers and the test harness.

| Metric | UDP baseline | UDP limit | Verified TLS baseline | Verified TLS limit |
| --- | --- | --- | --- | --- |
| Completed calls per active second | 90.00 | ≥ 85.50 | 89.99 | ≥ 85.49 |
| Setup p50 (ms) | 1.980 | ≤ 2.178 | 2.064 | ≤ 2.271 |
| Setup p99 (ms) | 4.018 | ≤ 4.822 | 4.073 | ≤ 4.888 |
| Process CPU (%) | 34.73 | ≤ 41.68 | 46.05 | ≤ 55.26 |
| OS peak RSS (MiB) | 304.38 | ≤ 334.81 | 200.25 | ≤ 220.28 |
| Sampled transaction dispatch depth | 1 | ≤ 3 | 1 | ≤ 3 |

The ordinary runs use mimalloc with queue diagnostics enabled. Compare future ordinary runs using the same instrumentation. The separate System allocator profile counts successful Rust allocations and reallocations per completed cycle. Its timing has a different allocator and instrumentation cost. The count covers Rust allocations in the benchmark process, including its workload driver and both peers. TLS allocations made outside the Rust allocator fall outside this counter. The initial DHAT run completed only 32 of 900 calls and was excluded.

## Allocation results

Each system-counter profile passed one warmup and five measured runs. All six runs completed the full 900-call workload. Count successful Rust allocation and reallocation calls during the load point and divide by completed call cycles.

| Workload | Median calls to allocator | Calls per cycle | Limit per cycle |
| --- | --- | --- | --- |
| UDP | 5,377,936 | 5,975.48 | ≤ 6,274.26 |
| Verified TLS | 6,649,255 | 7,388.06 | ≤ 7,757.46 |

## Reproduce the local workloads

Run the functional acceptance suite from the workspace root.

```sh
cargo test --locked --offline -p rvoip-sip --features dev-insecure-tls \
  --test sip_policy_acceptance_baseline --test ingress_receive_paths -- --nocapture
```

Build both optimized benchmark binaries with the same compiler settings used for this local baseline.

```sh
cargo test --locked --offline --release --no-run \
  --config profile.release.lto=false --config profile.release.codegen-units=16 \
  --config profile.release.debug=false -p rvoip-sip \
  --features perf-tests,dev-insecure-tls \
  --test perf_call_setup_cps --test perf_tls_overhead
```

Run [the benchmark runner](../../scripts/bench/sip_policy_baseline.py) for each binary with `udp` or `tls`, the path Cargo printed, a fresh evidence directory, the exact build command and `--diagnostics`. For allocation measurements add `perf-system-allocator` to the build and runner feature list, and use `--allocation-diagnostics`. The runner checks the workload identity, all reported outcomes, and the required metrics before accepting a run.

The [versioned measurements](sip-policy-baseline-v1.json) contain the per-run results, source and report digests, and exact commands. All four final profiles passed their warmup and five measured runs. These limits cover the named local UDP and verified TLS workloads. The receive-path matrix and acceptance suite record functional coverage for the other surfaces.
