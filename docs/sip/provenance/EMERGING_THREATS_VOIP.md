# Emerging Threats VoIP observation qualification

Item 5.5 evaluates eight optional alert signatures from the pinned
Emerging Threats Open VoIP feed. The file snapshot SHA-256 is
`b711f89737a56fafdf4e70dd03345bf9b9e0ace84728e8ce8f1fc2d2776b138d`.
Its location is a rolling feed. Reproduce against the exact saved bytes
and the individual SID revisions below.
[ET Open snapshot source](https://rules.emergingthreats.net/open/suricata-7.0/rules/emerging-voip.rules)

The feed header assigns BSD three-clause terms to the eight reviewed SIDs
and attributes the source to Emerging Threats © 2003–2026. Its conditions
require attribution, the permission conditions and disclaimer to remain
with redistributed material, and restrict use of names for endorsement.
Four differently labeled entries, `2100158` r4, `2100162` r5, `2100163`
r4 and `2100223` r2, are excluded because their titles indicate GPL and
the feed's SID-range notice indicates BSD. The worksheet contains original descriptions
of rule behavior. It distributes no ET rule expressions.

## Per-signature disposition

Inbound means external client to the home SIP listener on port 5060.
Outbound means the home SIP listener on source port 5060 to an external
peer. TCP entries apply the stated established flow direction. UDP entries
use the header's direction and datagram payload. Raw detection conditions
and alert windows are evaluated at the Suricata stage.
[Suricata payload semantics](https://docs.suricata.io/en/suricata-8.0.8/rules/payload-keywords.html) ·
[Suricata flow semantics](https://docs.suricata.io/en/suricata-8.0.8/rules/flow-keywords.html#flow) ·
[Suricata threshold modes](https://docs.suricata.io/en/suricata-8.0.8/rules/thresholding.html#type-both)

| SID and revision | Traffic and predicate | Alert threshold and attribution | rvoip disposition |
| --- | --- | --- | --- |
| `2003192` r4 | Inbound TCP, established toward server, initial six-byte INVITE match | `both`, 100 in 60 seconds, source address | Excluded. Requires TCP flow-scoped byte inspection and the alert window. A parsed INVITE transaction represents different work. |
| `2009698` r1 | Inbound UDP, initial six-byte INVITE match | `both`, 100 in 60 seconds, source address | Excluded. Requires datagram payload and source-window semantics. |
| `2003193` r5 | Inbound TCP, established toward server, initial eight-byte REGISTER match | `both`, 100 in 60 seconds, source address | Excluded. Requires TCP flow-scoped byte inspection and the alert window. |
| `2009699` r1 | Inbound UDP, initial eight-byte REGISTER match | `both`, 100 in 60 seconds, source address | Excluded. Requires datagram payload and source-window semantics. |
| `2003194` r6 | Outbound TCP, established from server, exact 401 status-line prefix within the initial 24 bytes | `both`, five in 360 seconds, source address | Excluded. Attributes locally generated challenges to the server address. rvoip's failed-proof detector uses the verifier outcome under a separate rule ID. |
| `2009700` r1 | Outbound UDP, exact 401 status-line prefix within the initial 24 bytes | `both`, five in 360 seconds, source address | Excluded. Legitimate challenge and successful-registration exchanges can satisfy the condition. |
| `2012296` r2 | Inbound UDP, case-insensitive raw CRLF-prefixed User-Agent spelling and spacing followed by the Asterisk PBX prefix | `limit`, one in 60 seconds, source address | Excluded. An ordinary Asterisk peer can match. The wire condition can also match outside the parsed header block. A decoded complete product token has different boundaries and scope. |
| `2011422` r2 | Inbound UDP, case-sensitive OPTIONS and space in the first eight bytes, then a case-insensitive legacy scanner sequence anywhere later in the payload | Each qualifying datagram, no threshold | Excluded. The match depends on a relative raw byte position. Ordinary OPTIONS is a control. |

Additional feed entries fall outside the reviewed observation set.
`2012297` r2 can match ordinary Zoiper software. `2022022` r1, `2022023`
r1, `2022024` r1 and `2021066` r2 cover H.323. `2002848` r7, `2003237`
r8, `2003474` r6 and `2003329` r7 are inactive in the pinned feed.

The optional pack inventory is empty. The existing scanner observation and
verified Digest failure rules retain their own IDs and input contracts.
Route authorization continues to use the exact verified route grant.
[Release provenance manifest](../../../crates/sip/sip-policy/RULE_PROVENANCE.json)

## Observed alert counts and timing

Suricata 8.0.8 loaded all eight selected signatures and matched the expected
53 alerts across 67 offline cases. The recording includes timestamps,
source and destination attribution, both TCP inspection profiles, window
reset and source-direction controls. The binary's SHA-256 is
`1344b302c764614e27d1bc5b7407443703ef9fdf1ae70a7b4a8471fa2163b0b8`.
[Normalized replay receipt](et-open-qualification.json)

| Alert family | First alert with TCP stream inspection | First alert with TCP packet-only inspection | First alert on UDP |
| --- | --- | --- | --- |
| INVITE | 50th synthetic exchange | 100th request | 100th datagram |
| REGISTER | 50th synthetic exchange | 100th request | 100th datagram |
| Outbound 401 | Third synthetic registration exchange | Fifth registration exchange | Fifth registration exchange |

The request-volume cases used one ordinary SIP request per established TCP
flow with normal teardown. With raw stream inspection, the engine can
inspect buffered bytes again on teardown. With raw stream inspection
disabled, the tests reach the configured packet-level threshold. The
registration exchanges included an ordinary challenge followed by a
successful response. The outbound alert attributed the challenge to the
server address in both transport families. The Asterisk control alerted
on an ordinary User-Agent. Ordinary OPTIONS and the scanner near-miss
produced zero scanner alerts.

## Decoded evaluator

The rvoip fixture evaluates the excluded pack as an empty observation
revision. A separate test-only rule, `fixture-unshipped-asterisk-product`,
shows how a single decoded product broadens the source signature. The
compiler rejects the two-token product name. The one-token approximation
also matches ordinary Asterisk traffic and the single-token near-miss.
Its effective decision remains Continue in Observe. The original
friendly-scanner rule retains its own independent ID. Each observation is
followed by granted and ungranted protected-route checks, which preserve
their respective Continue and Deny decisions.
[Decoded fixture](../../../crates/sip/sip-policy/tests/baseline_rules.rs)

The empty Observe revision evaluated all 4,292 SIP messages from the same
captures and produced zero imported alerts. The replay preserved both exact
route verdicts on every message. Shared payload corpus SHA-256
`f60f089ad62771b99dd8c3409b5df8cb8809811c6c5b2d20d5db1d8dcab46297`.

## Offline reproduction

Run the following from the rvoip workspace root with Suricata 8.0.8 and
the exact saved copy of the feed. The runner reads eight allowlisted SIDs,
writes synthetic captures to a new scratch directory, and invokes the
engine in offline capture mode. It saves the precise SIP messages from
those captures for the standalone rvoip evaluator.
[Offline runner](../../../scripts/ci/verify_sip_policy_suricata.py)

```sh
python3 -B scripts/ci/verify_sip_policy_suricata.py \
  --engine /path/to/suricata \
  --feed /path/to/pinned/emerging-voip.rules \
  --output-dir /private/tmp/et-open-sip-qualification
RVOIP_SIP_POLICY_ET_REPLAY=/private/tmp/et-open-sip-qualification/sip-payloads.json \
  cargo test --locked -p rvoip-sip-policy --test baseline_rules \
  empty_et_observe_replays_shared_offline_payloads -- --ignored --exact --nocapture
```
