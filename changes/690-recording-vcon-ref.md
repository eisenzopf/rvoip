---
section: Breaking changes
breaking: true
---
`RecordingComplete.vcon_ref` is filled in. A recording that is part of a
Session carries `VconRef::Local { uuid }`, the uuid of the Session's vCon,
fixed when the recording starts. It is a reference, not a finished vCon: the
vCon is written when the Session ends, so it may not exist yet, and it may
never exist if the vCon store write fails (`VconFailed`) or the process stops
first. `vcon_ref` is `None` when the `vcon` feature or
`Config::capture_session_vcon` is off, and for a recording outside a Session.
`VconReady` and `RecordingVconLinked` gain the same `uuid` once the vCon is
stored, and `VconStore::get_by_uuid` looks a stored vCon up by it. The
cross-crate events carry it as `vcon_uuid`.

`RecordingSink::try_write_now` is now the required per-frame method and
`write` the fallback for frames it hands back. `VecRecordingSink` reports
`duration_ms` (20 ms per frame on its busiest stream) instead of 0.

To migrate:

- Match `VconReady` and `RecordingVconLinked` with `..`; both are now
  `#[non_exhaustive]`, and the cross-crate `RecordingComplete`, `VconReady`
  and `RecordingVconLinked` gain `vcon_uuid`.
- A `RecordingSink` implements `try_write_now`. A sink that can only write by
  waiting returns `RecordingWrite::Pending(frame)`, which keeps the old
  behaviour; one that can take a frame into memory it owns returns
  `RecordingWrite::Done(..)`.
- `RecordingArtifact` is `#[non_exhaustive]`: build it with
  `RecordingArtifact::new(url)` and `with_bytes_written`, `with_duration_ms`
  and `with_content_hash`.
- `VconStore::get_by_uuid` has a default that finds nothing; a store that can
  look vCons up by uuid overrides it. `MemoryVconStore` and the Postgres store
  do.
