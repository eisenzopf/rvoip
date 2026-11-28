---
section: Security
breaking: false
---
Symmetric RTP no longer lets the first packet from any source capture a
call's media. Before this fix, one UDP packet sent to a media port ahead of
the real peer became the outbound destination, so the attacker received the
audio and the real peer was locked out. Every re-INVITE reopened that window.

A new `SymmetricRtpLatchPolicy` decides which sources may set the first latch.
The default, `NatAware`, latches:

- the signalled address at once;
- another port of the signalled IP after the probation run;
- any source whose packets pass SRTP authentication;
- plain RTP from another IP only when the signalled address is private,
  shared or unspecified (the peer is evidently behind NAT), and only after the
  probation run.

The signalled address reclaims a latch learned elsewhere. With nothing
signalled yet, the first valid packet still latches, and the latch is checked
again as soon as an address is signalled. A re-INVITE that repeats the
signalled address keeps the established latch. `SignalledIpOnly` and
`SignalledOrAuthenticated` are stricter, and `Any` restores the old behaviour.

Set the policy with `UdpRtpTransport::set_symmetric_rtp_latch_policy`,
`RtpSession::set_symmetric_rtp_latch_policy`,
`MediaSessionController::with_symmetric_rtp_latch_policy`, or in rvoip-sip with
`SipRuntimeConfig::with_symmetric_rtp_latch_policy`.

Inbound SRTP now commits its replay window only after the source check. A
replayed copy from another source can no longer starve the stream or pass
rebinding probation. RTCP from unexpected sources, both on the RTCP port and
multiplexed, is dropped before SRTCP or the session sees it, so an off-path
RTCP BYE no longer ends the stream.

Behaviour change: by default, plain RTP is now dropped from a peer that
signals a public address but sends from another IP. Where such peers must
work, select `SymmetricRtpLatchPolicy::Any` or use SRTP.
