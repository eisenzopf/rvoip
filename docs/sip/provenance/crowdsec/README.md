# CrowdSec Hub evidence for SIP policy

The two YAML files retain the exact bytes from CrowdSec Hub revision
`075c70f3ba722a4079de918cf8668c06aaa41ac7`. The [MIT notice](LICENSE)
applies to both files. They are inputs to offline qualification.

| Scenario ID | Pinned file | SHA-256 |
| --- | --- | --- |
| `crowdsecurity/asterisk_bf` | [Scenario](asterisk_bf.yaml) | `43bb0cfaf64bf6f4e2c3bcdb18d5791eae23443484838f79e8cb58d0d16b12a2` |
| `crowdsecurity/asterisk_user_enum` | [Scenario](asterisk_user_enum.yaml) | `34f8b68ab93046c9b1b746d0c5ecf6b749ef0eaef2ce15234a92e08c52bd01e0` |

The runtime uses rvoip's original Rust implementation over structured
authentication outcomes. The crate archive includes the upstream MIT notice
alongside its rule provenance.

## Offline comparison

Item 5.3 exercised the pinned scenarios through CrowdSec v1.8.1 TimeMachine
at engine commit `909b5157986a2b2c2163300fdaef5ed01289f7d2`. The Go test
supplies synthetic parsed authentication events to the upstream bucket
engine. The comparison covers event grouping, distinct targets, leak
timing, overflow, and alert suppression. The Rust test uses the same event
timelines and compares its returned rule IDs and timestamps.
[Engine commit](https://github.com/crowdsecurity/crowdsec/commit/909b5157986a2b2c2163300fdaef5ed01289f7d2) ·
[Shared timeline](../../../../crates/sip/sip-policy/tests/fixtures/crowdsec_behavior_timeline.json)

| Shared fixture | Expected alerts |
| --- | --- |
| Single-target burst | Volume at 500 ms |
| Distinct-target burst | Volume and distinct targets at 500 ms |
| Refill and retained distinct targets | Both at 10,000 ms |
| Suppression and expiry | Both at 0 and 60,000 ms. The overflow at 20,000 ms emits zero alerts. |
| Initial challenges | Zero alerts |
| One transaction repeated six times | CrowdSec emits volume at 500 ms. rvoip records one transaction and emits zero alerts. |
| Two tenants behind one source address | CrowdSec emits both at 500 ms. rvoip's tenant partitions each stay below threshold. |

Native failure attribution limits these rules to completed failure outcomes.
An ordinary Digest challenge produces no failed-proof observation. The tests
exercise the bucket engine on parsed events. Asterisk log parsing and
CrowdSec remediation fall outside this comparison.

Run the dependency-free CI comparison and the same timelines in Rust from the
rvoip workspace root. To repeat the source engine comparison, use cached Go
dependencies and either a clean checkout at the exact recorded commit or
the official source archive. The script checks the archive's SHA-256
`6a9219a2a2706e35b723750d581c697db54d32d1b3995216cc2838329e15f7dc`.
[Official source archive](https://codeload.github.com/crowdsecurity/crowdsec/tar.gz/909b5157986a2b2c2163300fdaef5ed01289f7d2)

```sh
python3 -B scripts/ci/verify_sip_policy_crowdsec.py
cargo test --locked -p rvoip-sip-policy --test crowdsec_behavior
python3 -B scripts/ci/verify_sip_policy_crowdsec.py --engine-archive /path/to/pinned/crowdsec.tar.gz
```
