# Workspace map

For orientation only. Everything below the front doors is a transitive
dependency of `rvoip` or `rvoip-sip`; depend on it directly only when you are
extending the platform itself.

| Family | Crates |
| --- | --- |
| **Front doors** | [`rvoip`](../crates/rvoip), [`rvoip-sip`](../crates/sip/rvoip-sip), [`rvoip-client`](../crates/rvoip-client) |
| Foundation | [`rvoip-core`](../crates/foundation/rvoip-core), [`rvoip-core-traits`](../crates/foundation/rvoip-core-traits), [`rvoip-infra-common`](../crates/foundation/infra-common) |
| SIP internals | [`rvoip-sip-core`](../crates/sip/sip-core), [`rvoip-sip-transport`](../crates/sip/sip-transport), [`rvoip-sip-dialog`](../crates/sip/sip-dialog), [`rvoip-sip-proxy`](../crates/sip/sip-proxy), [`rvoip-sip-registrar`](../crates/sip/sip-registrar), [`rvoip-sip-policy`](../crates/sip/sip-policy) |
| Media | [`rvoip-media-core`](../crates/media/media-core), [`rvoip-codec-core`](../crates/media/codec-core), [`rvoip-rtp-core`](../crates/media/rtp-core), [`rvoip-ice-core`](../crates/media/ice-core), [`rvoip-audio-send-queue`](../crates/media/rvoip-audio-send-queue), [`rvoip-audio-device`](../crates/media/rvoip-audio-device) |
| WebRTC and Connect | [`rvoip-webrtc`](../crates/webrtc/rvoip-webrtc), [`rvoip-rtc`](../crates/webrtc/rvoip-rtc), [`rvoip-webrtc-stack`](../crates/webrtc/rvoip-webrtc-stack), [`rvoip-amazon-connect`](../crates/webrtc/rvoip-amazon-connect) |
| UCTP | [`rvoip-uctp`](../crates/uctp/rvoip-uctp), [`rvoip-quic`](../crates/uctp/rvoip-quic), [`rvoip-webtransport`](../crates/uctp/rvoip-webtransport), [`rvoip-websocket`](../crates/uctp/rvoip-websocket) |
| MoQ | [`rvoip-moq`](../crates/moq/rvoip-moq), [`rvoip-moq-transport`](../crates/moq/rvoip-moq-transport), [`rvoip-moq-native`](../crates/moq/rvoip-moq-native), [`rvoip-moq-relay`](../crates/moq/rvoip-moq-relay) |
| Identity | [`rvoip-auth-core`](../crates/identity/auth-core), [`rvoip-users-core`](../crates/identity/users-core), [`rvoip-identity`](../crates/identity/rvoip-identity) |
| Extensions | See the [extension list](../README.md#extensions) |
