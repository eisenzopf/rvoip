# rvoip-vcon

> ⚠️ **Experimental surface** (unified `0.4.x` release) — API-unstable; expect breaking changes before `1.0`.

vCon (Virtualized Conversation) document model, builder, signer, validator, and
store, pinned to `draft-ietf-vcon-vcon-core` working-group commit `2342aba`.
Core Session finalization exposes persisted documents through `VconReady`.
`RecordingComplete.vcon_ref` names, by uuid, the Session vCon a recording will
belong to; that vCon is written when the Session ends and may never be.

Part of the [**rvoip**](https://github.com/eisenzopf/rvoip) workspace (the "rvoip 3"
unified real-time-communications stack). Published so the
[`rvoip`](https://crates.io/crates/rvoip) facade can expose it behind the `voip-3`
feature — see the [workspace README](https://github.com/eisenzopf/rvoip) and
`docs/INTERFACE_DESIGN.md` for how it fits into the architecture.

## Core wire format

New documents include `vcon: "0.4.0"`, a UUIDv8, and `created_at`.
Dialog `duration` is measured in seconds. Participant classification uses the
core `type` property (for example, `person`, `bot`, or `organization`);
conversation roles require a declared extension. The obsolete private `role`
property is not emitted.
Unknown extension properties are preserved during deserialization and declared
through `extensions` and `critical`.

```rust
use chrono::Utc;
use rvoip_vcon::{Party, VconBuilder};

let vcon = VconBuilder::new()
    .with_party(Party {
        name: Some("Alice".into()),
        kind: Some("person".into()), // serializes as "type"
        ..Party::default()
    })
    .recording(Utc::now(), 12.5, vec![0], "audio/opus")
    .build_validated()?;
# Ok::<(), rvoip_vcon::VconError>(())
```

Inline binary bodies use unpadded base64url. External content uses an HTTPS URL
and a `sha512-<base64url-no-padding>` token produced by `content_hash`.

## Signing

Unsigned output is the default. `sign_jws` explicitly creates the JWS General
JSON Serialization required by the draft:

```json
{
  "payload": "<base64url unsigned vCon>",
  "signatures": [{
    "header": { "x5u": "https://keys.example/signer.pem" },
    "protected": "<base64url alg and uuid>",
    "signature": "<base64url signature>"
  }]
}
```

`append_signature` adds another signature over the unchanged payload.
Verification requires a caller-provided trusted key; embedded `x5c` or `x5u`
metadata is never trusted automatically. RS256 is the recommended signing
algorithm for interoperability. HMAC signing is rejected.

## Encryption (`jwe` feature)

JWE support is opt-in: enable the `jwe` feature. It adds no dependencies to
default builds.

As the draft requires, the plaintext is the signed vCon. `encrypt_jwe`
produces the General JWE JSON Serialization for one recipient, with `cty`,
`enc` and `uuid` in the shared unprotected header:

```json
{
  "unprotected": { "cty": "application/vcon", "enc": "A256CBC-HS512", "uuid": "<vCon uuid>" },
  "recipients": [{ "header": { "alg": "RSA-OAEP" }, "encrypted_key": "<base64url>" }],
  "iv": "<base64url>",
  "ciphertext": "<base64url>",
  "tag": "<base64url>"
}
```

The caller chooses the algorithms:

- Key management (`alg`): `RSA-OAEP` (the draft's recommendation),
  `RSA-OAEP-256`, `A256KW`, `ECDH-ES+A256KW` on P-256, or `dir`.
- Content encryption (`enc`): `A256CBC-HS512` (the draft's recommendation)
  or `A256GCM`.

`decrypt_jwe_with` and `decrypt_jwe_slice` take a caller-supplied key
resolver. It sees `alg`, `enc`, `kid` and the vCon UUID, so tenant key
selection and key rotation stay with the caller. There is no global key
store. They also enforce these rules:

- The returned key must match the document's `alg`.
- Input over the configured `JweLimits` is rejected before it is parsed.
- Any tampering fails authentication.
- The decrypted vCon's UUID must match the header.

Errors never contain key material or plaintext. The decrypted `SignedVcon`
still has to be verified with `verify_jws_with`. Documents with more than
one recipient, compressed content, or `crit` headers are rejected for now.

## License

Licensed under the MIT License — see [LICENSE](https://github.com/eisenzopf/rvoip/blob/main/LICENSE).
