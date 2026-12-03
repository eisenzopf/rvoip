# SIP policy dependency and notice inventory

Item 2.5 records the standalone `rvoip-sip-policy` 0.5.2 resolution at workspace revision `3618c9dab` on `aarch64-apple-darwin`, with Cargo and Rust 1.95.0. The published manifest uses Cargo version ranges. A downstream lockfile can select other versions and feature combinations. Recheck the resolved graph and notices for the artifact being distributed. [Policy manifest](../../crates/sip/sip-policy/Cargo.toml) · [Workspace lockfile](../../Cargo.lock)

## Selected dependencies

The scanner matcher collects exact typed products into a fixed-size array of borrowed values. It uses ASCII case-insensitive equality on full product names and optional versions. The priority-ordered rules still select the first matching scoped rule. The existing transaction-owned `NewCallAdmission` gate handles native new-call load and rate limits, including its TLS reader hook. The standalone evaluator continues to use application-supplied transaction facts. Item 3.3 covers composition with the native gate. [Matcher](../../crates/sip/sip-policy/src/user_agent.rs) · [Native transaction gate](../../crates/sip/sip-dialog/src/transaction/overload.rs)

| Dependency | Resolved features and role | Artifact evidence and selected grant |
| --- | --- | --- |
| `arc-swap` 1.9.2 | Cargo requests the default feature set, which is empty in this release. Atomically publishes immutable mode and compiled revision together. Request handles share a compiled pack. | Published expression `MIT OR Apache-2.0`. Select MIT and preserve `LICENSE-MIT` and applicable copyright notices when redistributing its software. SHA-256 `c049c0be4daef0b145cb3555416b3b8ef5b7888a38aea1a3a155801fe7b0810b`. [Cargo artifact](https://static.crates.io/crates/arc-swap/arc-swap-1.9.2.crate) |
| `serde` 1.0.229 | The dependency edge requests default features and `derive`. The graph resolves `alloc`, `default`, `derive`, `serde_derive`, and `std`. Decodes typed, versioned pack fields. | Published expression `MIT OR Apache-2.0`. Select MIT and preserve `LICENSE-MIT` and applicable copyright notices when redistributing its software. SHA-256 `4148590afebada386688f18773da617792bf2ef03ffc1e4cbd2b1d45b023e0ba`. [Cargo artifact](https://static.crates.io/crates/serde/serde-1.0.229.crate) |
| `serde_json` 1.0.151 | Default and `std`. Parses the bounded JSON input. | Published expression `MIT OR Apache-2.0`. Select MIT and preserve `LICENSE-MIT` and applicable copyright notices when redistributing its software. SHA-256 `c841b55ecdae098c80dcae9cf767f6f8a0c2cdb3416bbef72181df4d0fe73f14`. [Cargo artifact](https://static.crates.io/crates/serde_json/serde_json-1.0.151.crate) |
| `rvoip-sip-core` 0.5.2 | Default and `sdp`. Provides borrowed parsed message types and SIP token grammar. | In-tree workspace path package at the reviewed revision, with workspace `MIT` grant and no registry checksum for the path dependency. [SIP core manifest](../../crates/sip/sip-core/Cargo.toml) · [Workspace MIT license](../../LICENSE) |

The SHA-256 checks used the cached normalized registry archives and matched every registry row to the lockfile. All three direct registry archives contain both `LICENSE-MIT` and `LICENSE-APACHE`. Arc-swap adds `rustversion` 1.0.23 as a proc-macro, while Serde selects `serde_core` and `serde_derive` 1.0.229. Serde JSON uses `itoa` 1.0.18, `memchr` 2.8.3, `serde_core` 1.0.229 and `zmij` 1.0.23 in this graph. Their cached archive digests also match the lockfile. Rustversion, Serde Core, Serde Derive, and Itoa declare `MIT OR Apache-2.0`, Memchr `Unlicense OR MIT`, and Zmij `MIT`. Each inspected archive contains a `LICENSE-MIT` file for the MIT option or grant. The arc-swap MIT text SHA-256 is `ff3f1cd12af8866d9bde961d6cc40df774cd131d484de31d3170c4b02b21a7b5`. The Serde and Serde JSON MIT texts share SHA-256 `23f18e03dc49df91622fe2a76176497404e46ced8a715d9d2b67a7446571cca3`. [Workspace lockfile](../../Cargo.lock)

The standalone Cargo package ships first-party source, metadata, tests and `LICENSE`, a byte-for-byte copy of the workspace MIT license. Cargo resolves dependency source from the declared packages, whose archives carry their own license texts. The workspace third-party source notice file records copied and forked source. When distributing an application or container that contains compiled third-party software, or when distributing vendored source, retain the required notices and license texts from that distribution's exact dependency closure. For the selected MIT grants, include the applicable copyright and permission notices, including the disclaimer from the license text. Use the whole resolved dependency graph of the distribution when assembling its notice bundle. [Workspace notice conventions](../../THIRD_PARTY_NOTICES.md) · [Workspace license policy](../../deny.toml)

Cargo packaging reported that the locked `pin-project-lite` 0.2.17 release is yanked in crates.io. The policy graph inherits it through SIP core and `tracing`. This qualification uses the existing workspace lockfile.

## Authentication observation dependencies

Item 5.3 selects the existing workspace RustCrypto releases for keyed,
tenant-scoped identifiers in the opt-in authentication observer. The policy
crate uses HMAC-SHA-256 and retains only fixed-width derived values for
credential targets. The original rules and route authorization can run
without installing the observer. [Workspace lockfile](../../Cargo.lock)

| Dependency | Role | Artifact and grant |
| --- | --- | --- |
| `hmac` 0.13.0 | Keyed MAC with the application-supplied identifier key | Select MIT from `MIT OR Apache-2.0`. SHA-256 `6303bc9732ae41b04cb554b844a762b4115a61bfaa81e3e83050991eeb56863f`. [Cargo artifact](https://static.crates.io/crates/hmac/hmac-0.13.0.crate) |
| `sha2` 0.11.1 | SHA-256 primitive for target identifiers | Select MIT from `MIT OR Apache-2.0`. SHA-256 `47d7069beb7d6ac7b9acd1039986e73443f24234f41074da099d6f994ac9ad19`. [Cargo artifact](https://static.crates.io/crates/sha2/sha2-0.11.1.crate) |

The policy edges use the declared default features. HMAC selects
`digest/mac`, and SHA-2 selects `digest/alloc` and `digest/oid`. Comparing all
targets under the locked standalone graph adds eight transitive packages
alongside HMAC and SHA-2. The added packages are `block-buffer` 0.12.1,
`cmov` 0.5.4, `const-oid` 0.10.3, `crypto-common` 0.2.2, `ctutils` 0.4.8,
`digest` 0.11.3, `hybrid-array` 0.4.13 and `typenum` 1.20.1. All ten cached
registry archives match their lockfile checksums and include a
`LICENSE-MIT` grant. Retain the applicable copyright and permission notice
from the exact dependency archives in a redistribution. CrowdSec's MIT
notice covers the scenario adaptation, whose offline source inputs have
separate revision and digest pins. [Pinned scenarios](provenance/crowdsec/README.md) ·
[Packaged scenario notice](../../crates/sip/sip-policy/notices/CROWDSEC-HUB-MIT.txt)

## Deferred libraries

The locked standalone policy graph excludes all three candidates on every Cargo target. Both SIP facades bring in the policy crate only with their `sip-policy` feature. The existing SIP facade graph resolves Moka independently through Hickory DNS and rvoip authentication. The entries below record the adoption tests for any future proposal.

| Candidate | Evidence | Gate before adoption |
| --- | --- | --- |
| `aho-corasick` 1.1.4 | Workspace lock entry and matching registry SHA-256 `ddd31a130427c27518df266943a5308ed92d4b226cc639f5a8f1002816174301`. Published `Unlicense OR MIT`, with the MIT option in `LICENSE-MIT`. [Cargo artifact](https://static.crates.io/crates/aho-corasick/aho-corasick-1.1.4.crate) | Use the existing exact typed-product matcher as the oracle. Require identical effective/would action, reason, rule ID, and priority result for the bounded corpus, including comments, substring near-misses, versions, duplicate headers, missing headers, and limits. Measure latency, CPU, allocation and peak RSS for both a representative small pack and a pack at the 128-rule limit. Require reproducible improvement in the intended large-pack workload and preserve the existing small-pack budgets. |
| `governor` | Pinned upstream source manifest at commit `c14b7fff8c0dff52e4e337e683e976c488017051` declares `MIT`, version 0.10.4. Exact registry release and activation features remain for the adoption review. [Pinned manifest](https://github.com/boinkor-net/governor/blob/c14b7fff8c0dff52e4e337e683e976c488017051/governor/Cargo.toml) · [Fake clock API](https://docs.rs/governor/0.10.4/governor/clock/struct.FakeRelativeClock.html) | Use `RateLimiter::hashmap_with_clock` or `dashmap_with_clock` with `FakeRelativeClock` and compare each `check_key` result against an independent refill oracle for burst exhaustion, partial and complete refill, exact time boundaries, and independent keys. Verify cleanup after idle expiry with `retain_recent` and stress configured key capacity under churn. Keep the application's hard key limit outside the keyed limiter. Record peak live keys and RSS, cleaning cost, allocation count, p99 admission latency and contention. Require no violation of the aggregate budget, and a measured advantage over the existing rvoip limiter or bounded state for the specific new rate limit being evaluated. |
| Moka 0.12.16 | Workspace lock entry and matching registry SHA-256 `4293f18e7567a1caf3c584855554377025c65e0aa445344d04171f5ad63d19b9`. Published `(MIT OR Apache-2.0) AND Apache-2.0`. Its `NOTICE` identifies two Apache-only Caffeine-derived files. Notice SHA-256 `f6d3f84b39d597c19748c6b50a04abe1634edb3c0b15392daa217ec44119f652`. Preserve the applicable Apache-2.0 license and readable NOTICE attribution in a redistribution, along with any notices required by the selected license for the rest of the source. [Cargo artifact](https://static.crates.io/crates/moka/moka-0.12.16.crate) | Evaluate only as an observation cache. Force capacity eviction, expiry and maintenance lag under churn, then verify that permissions, hard permit counts and admission decisions exactly match independently managed state with the observation cache empty. Measure optional state loss and maintenance delays, resident entries, peak RSS, allocations, CPU and setup/admission p99 against the current observation-state design. Require a reproducible benefit for that optional path within its resource budget. |

Deferred candidates require exact, pinned dependency artifacts and notice review, an integrated equivalence result and repeatable measurements against the relevant existing phase 1 budget. Keep the workload and instrumentation fixed between the reference and candidate runs. [Acceptance and numeric budgets](SIP_POLICY_ACCEPTANCE_BASELINE.md)

## Verification

The snapshot suite pins revision A, publishes B, rejects an invalid C, and confirms that new readers retain B while the first reader still evaluates with A. A valid replacement retires A from rollback history. A stops contributing to the live compiled-pack count when the request handle releases its final strong reference. The concurrent publication and rollback tests also verify coherent revisions and modes. [Snapshot tests](../../crates/sip/sip-policy/tests/policy_revisions.rs)

The five native acceptance and receive-path tests passed. The protected-route fixture returned 404 with zero downstream requests, and registration renewal retained one refreshed binding. [Acceptance fixtures](../../crates/sip/rvoip-sip/tests/sip_policy_acceptance_baseline.rs) · [Receive-path fixtures](../../crates/sip/rvoip-sip/tests/ingress_receive_paths.rs)

The four Phase 1 profiles used the same host, compiler, release build settings, offered load and instrumentation as item 1.2. Each profile completed a warmup and five measured runs. Every run completed 900 calls with zero SIP call errors and zero transaction dispatch drops. Measurements cover local native UDP and verified server TLS with the policy feature off. Standalone tests exercise the evaluator separately. [Baseline and budgets](SIP_POLICY_ACCEPTANCE_BASELINE.md) · [Versioned rerun evidence](sip-policy-phase1-regression-2.5.json)

| Metric | UDP candidate / budget | Verified TLS candidate / budget |
| --- | --- | --- |
| Completed calls per active second | 89.99 / ≥ 85.50 | 89.99 / ≥ 85.49 |
| Setup p50 (ms) | 1.859 / ≤ 2.178 | 1.831 / ≤ 2.271 |
| Setup p99 (ms) | 3.498 / ≤ 4.822 | 4.379 / ≤ 4.888 |
| Average CPU (%) | 29.22 / ≤ 41.68 | 35.83 / ≤ 55.26 |
| Peak RSS (MiB) | 305.36 / ≤ 334.81 | 200.38 / ≤ 220.28 |
| Sampled queue depth (entries) | 1 / ≤ 3 | 1 / ≤ 3 |
| Allocation calls per cycle | 5,981.65 / ≤ 6,274.26 | 7,387.17 / ≤ 7,757.46 |

## Reproduction

Run the commands below from the workspace root. The facade trees confirm feature activation. The package list confirms the source artifact contents. When verifying a changed dependency, read the normalized `Cargo.toml` and notice files from the registry archive, then compare its checksum with `Cargo.lock`.

```sh
cargo tree --locked --offline -p rvoip-sip-policy -e normal,build --target all
cargo tree --locked --offline -p rvoip-sip-policy -e features --depth 2
cargo tree --locked --offline -p rvoip-sip-policy -e normal,build --depth 1 --format '{p} [{f}]'
cargo tree --locked --offline -p rvoip -e normal,build --prefix none
cargo tree --locked --offline -p rvoip --features sip-policy -e normal,build --prefix none
cargo package --locked --offline -p rvoip-sip-policy --list
cmp LICENSE crates/sip/sip-policy/LICENSE
```

To verify both local source archives together, run `cargo package --locked -p rvoip-sip-core -p rvoip-sip-policy`. This uses Cargo’s temporary registry for the workspace SIP core package.
