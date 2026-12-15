# rvoip-testkit

Fakes and conformance suites for testing code built on
[`rvoip-core`](../../foundation/rvoip-core): your own `ConnectionAdapter`,
media handling, or store backend. Nothing here touches the network.

Add it as a dev-dependency, at the same version as your other rvoip crates:

```toml
[dev-dependencies]
rvoip-testkit = "0.5.11"
rvoip-core = "0.5.11"
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

## Example

Accept an inbound call through a real `Orchestrator`, check what the adapter was
told, end the call, and read a frame from a fake stream:

```rust
use rvoip_core::adapter::EndReason;
use rvoip_core::stream::MediaStream;
use rvoip_testkit::{accepted_inbound_call, AdapterCall, FakeMediaStream};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // One call: an orchestrator, a fake adapter and a PCMU stream.
    let call = accepted_inbound_call(None).await;
    assert!(call
        .adapter
        .calls()
        .iter()
        .any(|command| matches!(command, AdapterCall::Accept(id) if *id == call.connection_id)));

    call.orch
        .end_connection(call.connection_id.clone(), EndReason::Normal)
        .await?;

    // A stream on its own, to test code that reads media.
    let stream = FakeMediaStream::pcmu();
    let mut inbound = stream.try_frames_in()?;
    stream.push_inbound(stream.frame(vec![0xff; 160], 0)).await?;
    let frame = inbound.recv().await.expect("the frame just pushed");
    assert_eq!(frame.payload.len(), 160);
    Ok(())
}
```

## Fakes

- `FakeConnectionAdapter` implements `ConnectionAdapter`. It records the
  commands in `AdapterCall`, with their arguments; read them back with
  `calls()`. They all succeed except `originate`, which returns
  `NotImplemented`. Methods with a default in the trait keep that default and
  are not recorded. `build()` returns the sender of the adapter's event stream,
  so a test drives the orchestrator by sending `AdapterEvent`s.
- `FakeMediaStream` implements `MediaStream` over channels. Push inbound frames
  with `push_inbound`, take the frames written to the stream with
  `take_outbound`. Each direction buffers 64 frames unless
  `with_channel_capacity` says otherwise. The inbound receiver has one owner,
  and `reserve_frames_in` rolls back when the reservation is dropped.
- `accepted_inbound_call` registers a fake adapter with one PCMU stream on a
  fresh `Orchestrator` and accepts one inbound Connection into a voice Session.

There is no fake signaling layer: signaling is internal to each adapter, and
`rvoip-core` has no signaling trait to fake. Send `AdapterEvent`s through the
fake adapter instead.

## Conformance suites

`conformance::message_store`, `conformance::conversation_store` and
`conformance::vcon_store` check the behaviour every implementation of the
matching `rvoip_core::store` trait must show, and panic naming the rule a store
breaks. Run them from a backend's own tests, with your store in place of the
in-memory one:

```rust
use rvoip_core::store::MemoryVconStore;

#[tokio::main]
async fn main() {
    let store = MemoryVconStore::new();
    rvoip_testkit::conformance::vcon_store(&store).await;
}
```

Each run writes under identifiers unique to that run, so the suites can run
against a shared durable store. They leave what they write in the store unless
the trait's `delete` is part of the check.

## Compatibility

The crate follows semver with the rest of the workspace. `AdapterCall` and
`AcceptedCall` are `#[non_exhaustive]`: match `AdapterCall` with a wildcard arm
and read `AcceptedCall`'s fields by name. A later release may make a suite check
more of a store trait's documented contract, so a store that breaks a rule can
start failing after an upgrade.
