# rvoip-sip-policy

The SIP policy library evaluates parsed messages and facts supplied by a SIP application. Construct a pack in Rust or decode a versioned JSON pack with `PolicyPack::from_json`, then validate and compile it with `PolicyEngine::compile`. A default engine returns `Continue` and delegates to the application's existing checks.

## JSON pack version 1

This example returns a discard decision for a synthetic product on the selected listener and requires a verified grant before protected route operations. Revisions identify the pack. Version 1 accepts an empty rule list.

```json
{
  "schema_version": 1,
  "revision": 17,
  "rules": [
    {
      "id": "scanner.fixture",
      "stage": "ingress",
      "priority": 100,
      "scope": {"type": "listener", "listener_id": "public-sip"},
      "condition": {"type": "user_agent_product", "product": "FixtureScanner"},
      "action": "discard"
    },
    {
      "id": "route.require-permission",
      "stage": "authorization",
      "condition": {"type": "require_route_permission"}
    }
  ]
}
```

- The required rule fields are `id`, `stage`, and `condition`. Priority defaults to 0. Scope defaults to `{"type":"any"}`. Listener IDs match case-sensitively and use the same syntax as rule IDs.
- `user_agent_product` applies to parsed SIP requests at ingress and supports `discard` or `continue`. Its default is `discard`. The engine matches whole product names with ASCII case folding. Set `version` for an exact ASCII case-insensitive version match. When omitted, the rule also matches a product without a version. Parenthesized comments and malformed product entries carry no product identity.
- A `user_agent_product` rule screens only initial requests by default: an INVITE, REGISTER or OPTIONS with one To header and no To tag. In-dialog requests (BYE, ACK, re-INVITE, UPDATE) and CANCEL from a matching product continue, so an established or ringing call can always end cleanly. Set `"initial_request_only": false` on the rule to screen every request from the product. `initial_request_only` defaults to `false` for other conditions, and `true` is rejected outside the ingress stage. A rule built in Rust with `Rule::new` screens every request unless you call `Rule::with_initial_request_scope`.
- `require_route_permission` applies at authorization with unrestricted rule scope and retains the existing verified-principal and exact-route checks. Published inbound routes may continue anonymously. Protected operations require a same-tenant grant for the verified principal and resolved destination and action. An ingress decision cannot authorize a route.
- Within a stage, the highest priority matching rule wins. Equal priority uses ascending, case-sensitive rule ID. Pack compilation rejects equal-priority rules with different actions when both can match the same input. Listener scope disambiguates rules on different listeners. Multiple products in a message can match multiple predicates.

## Bounds and errors

The compiler accepts at most 128 rules. JSON input is capped at 64 KiB before decoding. IDs are unique and contain 1–64 ASCII bytes, starting with an alphanumeric character and followed by alphanumerics, periods, underscores, or hyphens. Priorities range from 0 to 1000. Product names and versions contain 1–128 bytes of SIP token characters.

When an ingress rule applies to the request’s listener, inspection reads at most 128 headers and 32 typed User-Agent entries, with a total of 4096 bytes of normalized User-Agent entries. Repeated typed User-Agent fields contribute to the same budget. If inspection exceeds a bound, the ingress result is `Continue` with reason `InspectionLimit`. The application's existing framing and admission controls apply independently.

Omit optional fields to select their defaults. Explicit null values, unknown fields, and invalid schema, scope, stage, action, or predicate combinations result in a pack error. The stage error carries the rule ID and both the configured and required stages.

## Modes, reload and rollback

Install a revision with `engine.reload(pack, Mode::Observe)` and use `engine.begin_request()` once per request. Keep that handle through ingress, transaction admission and route authorization. Each stage uses the same mode and revision, including during reloads. Engine-level evaluation methods take a fresh snapshot for each call.

```rust,ignore
engine.reload(pack, Mode::Observe)?;
let request = engine.begin_request();
let ingress = request.screen_message(&message, &ingress_context);
// Apply ingress.action before proceeding.
let transaction = request.admit_transaction(&transaction_context);
// Apply transaction.action and the application admission checks.
let admission = request.authorize(&authorization_context, &route_facts);
// Apply admission.action before the protected operation.
```

Apply `Decision.action` at the corresponding stage. Disabled continues through existing application checks without evaluating rules. Observe also continues through those checks and exposes the enforce-equivalent result in `Decision.would_action`. Enforce applies the rule's result. When a request pins a revision, all decisions for that request report it even if the engine later changes mode or revision.

A reload validates the new pack before publishing it atomically. Each installed revision must be newer than every revision previously installed in the engine. A rejected reload leaves the published state and rollback target intact. Use `set_mode` to change enforcement for new requests and `rollback` to restore the previous compiled pack with the current mode. The former active pack becomes the new rollback target.

The engine retains at most four distinct compiled revisions, including the active pack, one rollback target, and packs held by requests. At the limit, a reload can replace a rollback target that has no other owner, or it returns `ReloadError::RevisionCapacity` for retry after a request releases its handle. Mode changes and rollback reuse existing packs. The count covers retained compiled revisions across request lifetimes.

Request handles keep their revision alive for as long as the caller holds them. `rvoip-sip-proxy`, for example, keeps a request's handle with its response context for up to 64 seconds, so more than about two reloads inside that window under steady traffic can reach the bound. `RevisionCapacity` changes nothing: the active pack keeps serving. Retry the same reload after older requests finish, and batch rapid configuration edits into one revision where possible.

## Local rate and concurrency limits

Share one limiter for each budget on a node. Keep the limiters alive across policy pack reloads so a reload preserves outstanding capacity and consumed rate budget. These limits operate independently of pack mode. The SIP stack's `NewCallAdmission` remains the transaction-aware gate for native new INVITEs.

Use separate `RateLimiter` instances for per-listener packet pressure and verified-principal attempts. Charge the packet budget with the peer IP observed by the listener. Charge the principal budget after verification using a canonical issuer, tenant and subject. Retransmissions contribute to the packet budget. Count the matched transaction once when charging a transaction budget.

The aggregate bucket applies to every allowed charge. At the key cap, an unknown key uses the aggregate bucket and contributes to the saturation counter, including when the aggregate budget denies the attempt. Tracked keys retain their individual budgets. A denied charge consumes neither budget. Expiry requires both the configured idle period since the last successful charge and a fully refilled budget. Charging reclaims at most eight due entries per operation. Collect stats off the reader path when possible, since a stats read reclaims all due entries. Set the key cap to zero for an aggregate-only budget. `RateDecision::AllowedAggregateFallback` allows processing to continue and indicates that the aggregate budget was charged.

After authorizing a new operation, reserve concurrency before creating downstream work. Keep the `ConcurrencyPermit` for the lifetime measured by the limit. For active calls, retain it through a successful final response and release it at teardown. Timeout, cancellation and unsuccessful final response handlers can share the permit and call `release()`. The first release returns `true` and frees the capacity. Drop returns any remaining reservation.

```rust,ignore
use std::time::{Duration, Instant};
use rvoip_sip_policy::{ConcurrencyLimiter, RateLimit, RateLimiter, RateLimiterConfig};

let aggregate = RateLimit::new(200, Duration::from_secs(1), 100)?;
let per_source = RateLimit::new(20, Duration::from_secs(1), 10)?;
let config = RateLimiterConfig::new(aggregate, per_source, 1024, Duration::from_secs(30))?;
let packets = RateLimiter::new(config, Instant::now);
let active_calls = ConcurrencyLimiter::new(100, 10)?;
```

Each rate limiter supports up to 65,536 tracked keys. Each concurrency limiter supports up to 65,536 live permits. Each verified principal component can contain up to 256 bytes. The limiter retains randomized fingerprints of verified principal identifiers. A fingerprint collision shares the affected quota. Live concurrency reservations remain charged until release.

For multiple service instances, each limiter measures local capacity. A fleet-wide hard quota needs partitioned capacity or separate coordination.

## Bundled baseline

Use `baseline::scanner_observation(revision, listener_id)` to start with listener-scoped product observations. The engine starts in Observe. Two products report a hypothetical discard. SipCLI also has legitimate calling uses, so a match returns its rule ID with `Continue`. [SipCLI product documentation](https://www.kaplansoft.com/sipcli/)

Use `baseline::route_permissions(revision)` for an independent Enforce engine. Applications supply verified principals and exact route grants. Keep the observation and route engines on their respective hooks so changing scanner enforcement does not change route authorization.

The [baseline catalog](BASELINE_RULES.md) describes the decoded fields, methods, intended exceptions, source basis and fixture for each rule. The packaged [provenance manifest](RULE_PROVENANCE.json) identifies the original rvoip entries and records the evidence required for upstream adaptations.

From the repository root, validate the distribution inputs with `python3 scripts/ci/check_sip_policy_provenance.py`. Release packaging also checks the manifest, catalog and required notices inside the Cargo archive. Application-authored packs use the normal policy compiler.

The optional [authentication behavior observer](AUTH_FAILURE_RULES.md) detects bursts of completed failed proofs and distinct targeted accounts.

## SIP application adapters

The [adapter matrix and runnable examples](../../../docs/sip/SIP_POLICY_ADAPTERS.md) cover custom receive loops, endpoint screening, bundled registration and stateful proxy authorization.

## Offline discovery

Use the [discovery API](../../../docs/sip/SIP_POLICY_DISCOVERY.md) to compare
redacted observations across comparable listener and tenant windows. It
produces typed candidate patterns with coverage and exact aggregate
denominators for offline replay.

## License

Released under the [MIT license](LICENSE).
