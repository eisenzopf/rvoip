# rvoip-testkit

Reusable fakes and conformance suites for testing code built on `rvoip-core`.
It is a dev-dependency and is not published to crates.io yet; depend on it by
path from inside this workspace.

```toml
[dev-dependencies]
rvoip-testkit = { path = "../../tools/rvoip-testkit" }
```

## Fakes

- `FakeConnectionAdapter` implements `ConnectionAdapter`. Every command
  succeeds (except `originate`, which is not implemented) and is recorded;
  read them back with `calls()`. `build()` returns the sender of the adapter's
  event stream, so a test drives the orchestrator by sending `AdapterEvent`s.
- `FakeMediaStream` implements `MediaStream` over channels. Push inbound frames
  with `push_inbound`, take the frames written to the stream with
  `take_outbound`. The inbound receiver has one owner, and
  `reserve_frames_in` rolls back when the reservation is dropped.
- `accepted_inbound_call` registers a fake adapter with one PCMU stream on a
  fresh `Orchestrator` and accepts one inbound Connection into a voice Session.

There is no fake signaling layer: signaling is internal to each adapter, and
`rvoip-core` has no signaling trait to fake. Send `AdapterEvent`s through the
fake adapter instead.

## Conformance suites

`conformance::message_store`, `conformance::conversation_store` and
`conformance::vcon_store` check the behaviour every implementation of the
matching `rvoip_core::store` trait must show, and panic naming the rule a store
breaks. Run them from a backend's own tests:

```rust,no_run
#[tokio::test]
async fn my_store_conforms() {
    let store = rvoip_core::store::MemoryVconStore::new();
    rvoip_testkit::conformance::vcon_store(&store).await;
}
```

Each run writes under identifiers unique to that run, so the suites can run
against a shared durable store.

## Limits

Unit tests inside `rvoip-core`'s own `src/` cannot use this crate: it depends
on `rvoip-core`, so a dev-dependency from there would build a second copy of
the crate. Integration tests in `tests/` can.
