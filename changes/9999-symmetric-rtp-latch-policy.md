---
section: Security
breaking: false
---
Symmetric RTP no longer lets the first packet from any source capture a
call's media. Before this fix, one UDP packet sent to a media port ahead of
the real peer became the outbound destination, so the attacker received the
audio and the real peer was locked out. Every re-INVITE reopened that window.

A new `SymmetricRtpLatchPolicy` decides which sources may set the first latch.
The default, `LearnAtSetup`, latches:

- the signalled address at once;
- any source whose packets pass SRTP authentication at once;
- plain RTP from any other port or IP only after the same-SSRC probation run
  (three packets by default, which are not delivered).

Learning happens only at call setup and after the signalled address really
changes, as with Asterisk's `strictrtp`. Once latched, a source on another
IP is refused until signalling names a new address. A re-INVITE that repeats
the signalled address keeps the established latch and does not reopen
learning. The signalled address reclaims a latch learned elsewhere. With
nothing signalled yet, the first valid packet still latches, and the latch is
checked again as soon as an address is signalled.

So one spoofed packet, or any spoofed run shorter than probation, can no
longer capture a call. Unencrypted RTP can still lose a race during the
setup-time learning window to an off-path sender that completes probation
before the real peer's first packet arrives; a packet from the exact
signalled address then takes the latch back. SRTP or ICE closes this window.

Deployments that want a narrower window can opt in to a stricter policy:

- `NatAware` learns plain RTP from another IP only when the signalled address
  is private, shared (CGNAT), link-local or unspecified;
- `SignalledOrAuthenticated` learns only the signalled IP or SRTP-authenticated
  sources;
- `SignalledIpOnly` learns only the signalled IP.

`Any` restores the old first-packet-wins behaviour.

Set the policy with `UdpRtpTransport::set_symmetric_rtp_latch_policy`,
`RtpSession::set_symmetric_rtp_latch_policy`,
`MediaSessionController::with_symmetric_rtp_latch_policy`, or in rvoip-sip with
`SipRuntimeConfig::with_symmetric_rtp_latch_policy`.

Inbound SRTP now commits its replay window only after the source check. A
replayed copy from another source can no longer starve the stream or pass
rebinding probation. RTCP from unexpected sources, both on the RTCP port and
multiplexed, is dropped before SRTCP or the session sees it, so an off-path
RTCP BYE no longer ends the stream.

Behaviour change: plain RTP from a source other than the signalled address now
needs a three-packet probation run before it is delivered and becomes the
outbound destination, and a latched call no longer moves to a new IP until the
signalled address changes. `SymmetricRtpLatchPolicy::Any` restores the old
behaviour.
