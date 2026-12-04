# Authentication behavior observations

Both optional observations operate on completed authentication outcomes.
Use `AuthFailureObserver` in a custom verifier adapter, or share it across
opt-in listener and registrar adapters. The supplied listener and tenant
identify the configured admission boundary. The source address comes from
the receiving transport.

| ID | Accepted event and trigger | Effect |
| --- | --- | --- |
| `crowdsec-asterisk-failed-auth-volume` | A distinct, completed failed Digest transaction enters the bucket for its listener, tenant and source address. Five events fit in an empty bucket. An event that exceeds the replenished capacity can emit an observation. | Observation with this exact rule ID. |
| `crowdsec-asterisk-distinct-targets` | The same event also enters a separate bucket when the verifier adapter supplies a new canonical target. Each target counts once while its 60-second entry is active or until an overflow clears the set. | Observation with this exact rule ID, independent of the volume rule. |

Both observations use a ten-second refill interval and a one-minute alert
suppression interval. Inspect each rule independently when a burst crosses
both thresholds. Retain the generated alert as an observation alongside the
verifier outcome so that the SIP response and application route decision
remain authoritative.

For custom adapters, submit only a verifier-confirmed failed proof with the
authoritative transaction identity. Native Digest adapters use failed proofs
after they check the challenge and bind it to the request. Missing credentials,
stale or unknown nonces, malformed attempts, replays and verifier errors do
not enter these two buckets. A failed proof without a resolved canonical
target can count toward volume. The listener adapter covers INVITE, OPTIONS
and REGISTER. The bundled registrar adapter covers REGISTER. Both obtain
canonical targets from the applicable tenant's provisioned account mapping.
Native credential aliases mapped to one trunk share one target. A custom
verifier can supply separate canonical account identifiers when it treats
those credentials as separate targets. Native adapters expose shared observer
statistics. Direct evaluator calls return per-event alerts with a rule ID
and monotonic timestamp.

The library derives keyed target identifiers and bounds source groups,
tracked transactions and per-group distinct targets. An event that cannot
be recorded because of a capacity limit or contention contributes to the
observer's aggregate drop counts. The verifier's normal SIP response still
applies. Configure an independent high-entropy key per deployment. Keep the
same observer handle across reloads to retain existing observation windows.
Target key rotation recognizes the previous key for 60 seconds. Call
`prune_expired()` on an application maintenance task to reclaim idle
entries even when no failed proof arrives.

These are adaptations of CrowdSec Hub's Asterisk scenarios to rvoip's
authenticated event source. They are labeled `adapted` in the
[provenance manifest](RULE_PROVENANCE.json). The package includes
[CrowdSecurity's complete MIT notice](notices/CROWDSEC-HUB-MIT.txt).
