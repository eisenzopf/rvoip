---
section: Fixed
breaking: false
---
The `rvoip-rtp-core` adaptive jitter buffer (`AdaptiveJitterBuffer`) now
compares RTP sequence numbers and timestamps with serial-number arithmetic
(RFC 3550, RFC 1982). Wrap-around at 65535 -> 0 and `u32::MAX` -> 0, and
extreme values, no longer overflow in debug builds or mis-order packets: a
packet from before a wrap plays before one after it, a full buffer drops its
oldest packet rather than its numerically lowest one, and the jitter estimate
across a timestamp wrap is the real step. A sequence-number jump backwards
beyond the reorder window is confirmed by a second consecutive packet, after
which the buffer resynchronizes on the new numbering (RFC 3550 §A.1).

RFC 4733 telephone-event (DTMF) is now decoded only on the payload type
negotiated for it. `UdpRtpTransport` and `RtpSession` gain
`set_telephone_event_payload_type(Option<u8>)` and
`telephone_event_payload_type()`; packets on any other payload type, 101
included, are delivered as media like any payload type that was not
negotiated, and telephone events on the set payload type are still counted in
the stream statistics. The `rvoip-rtp-core` default stays 101. In
`rvoip-media-core`, a session now decodes telephone-event on the payload type
recorded with `MediaConfig::with_telephone_event` (which `rvoip-sip` sets from
the SDP answer, so a payload type other than 101 now works) and on none when
no format is recorded. This changes the default for `MediaSessionController`
users that never record a format: payload type 101 is no longer DTMF for
them. To keep the previous behaviour, record
`TelephoneEventFormat { payload_type: 101, clock_rate: 8000 }` with
`MediaConfig::with_telephone_event`, or call
`RtpSession::set_telephone_event_payload_type(Some(101))`.
