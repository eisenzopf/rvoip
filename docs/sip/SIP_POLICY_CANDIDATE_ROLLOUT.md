# Candidate holdout and rollout

The [discovery module](SIP_POLICY_DISCOVERY.md) produces a typed idea from
historical telemetry. `discovery::replay` compares that idea against a new
capture. `discovery::governance` lets the application preview the resulting
signal and explicitly approve a limited rollout. Both operate on closed
observation windows and are available to applications that use the
standalone SIP policy crate.

## Replay a frozen holdout

Pass the discovery report, independent holdout labels, and a `ReplayContext`
to `validate_candidate`. The holdout starts at or after the exclusive end
of the full training schedule and ends no later than the fixed replay
clock. Supply the expected number of windows so absent capture can be
reported. Use the same width, telemetry boundaries, listener, tenant
pseudonym and epoch. The baseline pin combines the authorization revision
with a digest of the application's exact authorization pack and
decision-affecting configuration, including its mode. Keep the baseline
identity and independent label manifest with the redacted capture in
application storage.

A replay compares the baseline's observed authorization outcomes with
the proposed additional signal. Every holdout authorization decision must
attest to the pinned revision for that cohort to qualify. An unrelated
ingress revision has its own meaning. A missing, unlabeled, sampled, or
revision-unverified interval makes the corresponding cohort ineligible.
Baseline and label digests, the capture digests, the hypothetical per-window
difference, and the cohort impact counts are in the serialized report.

Labels come from an independent source. The candidate matches a whole
cohort window. To estimate legitimate impact conservatively, count every
new transaction in a known-good window where the candidate would add a
signal. The holdout reports that upper bound over all known-good new
transactions and separately reports the known-good window match rate.
A cohort also needs a matching independently labeled abuse window.

## Approve a limited experiment

Start a `CandidateRollout` in shadow with the validated replay result.
Evaluate a fully observed window at or after the replay time with the
pinned baseline. Each proposed enrollment needs this prospective shadow
observation. A shadow match can be shown to an operator as a preview.

An authenticated control-plane operator supplies the immutable replay
digest, their ownership and approval identifiers, the exclusive expiry,
and the exact cohorts to enroll. Each cohort carries its own maximum
known-good window and transaction match rates in parts per million.
Approval checks both rates with exact integer comparisons. Each cohort
must independently pass its declared limits.

Active evaluation uses the same canonical window grid and returns an
approved signal only for an enrolled cohort, a complete observation
period after approval, the reviewed baseline, and a time before expiry.
Treat the result as a signal observed at the time of evaluation. A
consumer that retains a display or downstream gate should recheck
rollout state and invalidate cached signals on rollback or a baseline
change. The rollout falls back to baseline behavior while the supplied
baseline differs. The same exact reviewed identity can be used again
before the exclusive expiry if the approval remains active.

The stored expiry and explicit rollback are terminal for this rollout.
The rollback target is the reviewed baseline identity, which the
application already owns. A monotonic application clock prevents an
expired approval from reappearing after a backwards time adjustment.
The rollout exports aggregate signals. The live SIP policy engine and
route authorization retain their existing caller-owned publication path.

Persist `RolloutAudit` with the application's existing storage. Its
versioned JSON preserves the independently labeled replay, shadow
evidence, approval owner, expiry, exact scope and budgets, and any
rollback. Receipt readback yields an evidence value. To create a new
approved rollout after restarting the governance process, validate the
stored capture and record the new control-plane approval using the
ordinary shadow and approval flow.

## Verification

The deterministic holdout passes twice with byte-identical output,
including when both window and detail order change. The seeded cohorts
produce (0/128) and (80/112) exposed known-good new transactions. The
second cohort fails a zero-impact approval and the exact upper-bound
comparison distinguishes 714,285 from 714,286 parts per million. Both
have independently confirmed pattern evidence.

A second fixture runs the real UDP proxy while an independent offline
worker analyzes its redacted route output. A cumulative counter
regression stops the worker and disconnects the exporter while a
permitted INVITE is paused at the routing boundary. The admitted call
continues with 200, ACK and BYE. An exact granted route still forwards
before and after the failure. A separate protected route returns 403
with zero forbidden downstream branches. The active authorization
revision remains 1 throughout.

Rust 1.95.0 on aarch64-apple-darwin passed all 13 discovery tests,
including five holdout and governance cases. The two standalone feature
runs each passed 76 integration tests and one doctest, with one external
verification test intentionally ignored. The four proxy suites passed 61
tests. Fixture SHA-256 digests were `7b23853ecb996f3131467029990612e4c32886a45a11c67bc67bbaa0d36e5487` for governance and
`0c9f43c55bc217d6809cc01d4463aa6e044858f82d14a6843b3f3b1d2bce521a` for native proxy authorization.

```sh
cargo test --locked --offline -p rvoip-sip-policy --test discovery
cargo test --locked --offline -p rvoip-sip-proxy --features sip-policy \
  --test proxy_route_policy --test proxy_real_transports \
  --test proxy_routing_live --test stateful_proxy_single_target
```
