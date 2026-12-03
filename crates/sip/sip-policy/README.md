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

## License

Released under the [MIT license](LICENSE).
