---
section: Changed
breaking: false
---
UCTP hold adds no per-frame cost on the WebSocket WebRTC path: the route's
hold gate now drives the WebRTC stream's own sender state through the new
`MediaHoldGate::on_change` and `WebRtcMediaStream::set_outbound_held`, in
place of the relay task and extra channel hop that wrapped every stream.
`HoldGatedMediaStream`, added in the unreleased hold change, is removed. On
QUIC and WebTransport the per-frame hold check is now a single relaxed
atomic load. A held WebRTC sender drops frames and RFC 4733 events without
an error and without using RTP sequence numbers.
