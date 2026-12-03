---
section: Fixed
breaking: false
---
The `rvoip-core` bridge (the media graph and the cross-transport frame pump)
now treats a frame as RFC 4733 telephone-event (DTMF) only on its source leg's
negotiated telephone-event payload type, the rule `rvoip-media-core` applies to
an RTP session's receive path. With telephone-event negotiated on a payload
type N, frames on N pass through untranscoded and a frame on 101 is the leg's
media. With none negotiated, 101 is DTMF as before, unless 101 is the leg's
audio codec: its frames are then routed as that codec's media instead of being
forwarded as DTMF, and the media graph now admits a codec negotiated on
dynamic payload type 101.

`MediaGraphHandle::set_source_telephone_event(Option<TelephoneEventFormat>)`
records the format a source leg negotiated, and
`frame_pump::spawn_pump_with_telephone_event` does the same for a frame pump.
The rule is `frame_pump::bridge_telephone_event_payload_type`, and
`TelephoneEventFormat` is re-exported from `rvoip_core::bridge`. Recording
telephone-event on 101 restores the earlier handling of 101 for a leg whose
audio codec is on 101.
