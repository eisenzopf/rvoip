# rvoip-scim

SCIM 2.0 provisioning adapter for RVoIP users-core.

It maps SCIM Users and Groups onto `rvoip-users-core` users, roles, active
state, and external identity links, and serves them as an Axum router from
`ScimService::router()`. Admin requests are authorised by an
`rvoip-auth-core` `BearerValidator`, so tokens can come from users-core,
Keycloak/OIDC, OAuth2 introspection, or a custom enterprise service.

## Group storage

SCIM Group resources live in a `ScimGroupStore`. The default,
`InMemoryScimGroupStore`, keeps them for the life of the process, as before.
To keep groups across restarts and share them between instances, pass a
users-core store, which creates a `scim_groups` table in its migrations:

```rust
let store = Arc::new(users_core::SqliteUserStore::new(&database_url).await?);
// or users_core::PostgresUserStore with the users-core `postgres` feature
let scim = ScimService::new(auth_service, admin_bearer, config)?.with_group_store(store);
```

Groups are stored under `ScimConfig::provider_id`, so services with different
provider ids can share one database without seeing each other's groups.

If the group store or the users-core store fails (the database is unreachable,
for example), the `/Groups` and `/Users` endpoints answer
`503 Service Unavailable` so the SCIM client retries, rather than a `400` it
would treat as permanent.

A PATCH of a group reads the group, applies the operations and writes the whole
group back. Two concurrent PATCHes of one group (on one instance, or on several
sharing a store) can both start from the old group, and the later write
replaces the earlier one's change. Send changes to one group one at a time, or
use PUT with the complete group.

## Configuration

`ScimConfig::new(provider_id)` sets the defaults below; each has a builder
setter.

| Field | Default | Setter |
| --- | --- | --- |
| `read_scope` | `scim.read` | `with_read_scope` |
| `write_scope` | `scim.write` | `with_write_scope` |
| `default_roles` | `["user"]` | `with_default_roles` |
| `max_request_body_bytes` | 2 MiB | `with_max_request_body_bytes` |
| `max_group_members_per_request` | 10,000 | `with_max_group_members_per_request` |

`max_request_body_bytes` caps every request body sent to the SCIM router. The
router wraps each body in this limit (`tower_http`'s `RequestBodyLimitLayer`).
That stacks with any limit the application sets where it mounts the router, so
the smallest wins and SCIM's limit only ever tightens:

- disabling or raising `DefaultBodyLimit` at the mount does not widen it;
- a smaller `DefaultBodyLimit` at the mount still applies;
- axum's own extractor limit (2 MiB unless the application changes it) still
  applies, so to accept SCIM bodies over 2 MiB, raise `max_request_body_bytes`
  *and* raise or disable `DefaultBodyLimit` where the router is mounted.

A larger body gets `413 Payload Too Large`.

`max_group_members_per_request` caps the `members` one request may carry:
POST and PUT of a Group, and a PATCH that replaces `members`. It applies to the
router and to the direct `ScimService` methods. Over the cap, the service
returns `ScimError::InvalidValue`, which the router sends as a `400` SCIM error
(RFC 7644 §3.12):

```json
{
  "schemas": ["urn:ietf:params:scim:api:messages:2.0:Error"],
  "scimType": "invalidValue",
  "detail": "a request may carry at most 10000 group members; this one carries 10001",
  "status": "400"
}
```

PATCH supports only `replace` of `members`, which carries the whole
membership, so splitting a membership across PATCH requests does not get past
the cap: to provision a larger group, raise the cap.
