---
section: Security
breaking: false
---
**Behaviour change: symmetric RTP now latches by policy.** The new default,
`SymmetricRtpLatchPolicy::LearnAtSetup`, changes two things:

- plain RTP from a source other than the exact signalled address now needs a
  three-packet same-SSRC probation run before it is delivered and becomes the
  outbound destination, and learning happens only at call setup or after the
  signalled address changes;
- a latched call no longer moves to another IP until the signalled address
  changes, or `SymmetricRtpPolicy::allow_ip_change` is set. Same-IP port
  rebinds keep the existing `SymmetricRtpPolicy` limits (probation and
  `max_rebindings`).

To restore the old first-packet-wins behaviour, set
`SymmetricRtpLatchPolicy::Any`, for example
`SipRuntimeConfig::default().with_symmetric_rtp_latch_policy(SymmetricRtpLatchPolicy::Any)`.

Before this change, the first packet from any source could set a call's
symmetric-RTP latch and become the outbound destination, and every re-INVITE
reopened that window. The default `LearnAtSetup` latches:

- the signalled address at once;
- any source whose packets pass SRTP authentication at once;
- plain RTP from any other port or IP only after the same-SSRC probation run
  (three packets by default, which are not delivered).

Learning happens only at call setup and after the signalled address really
changes, as with Asterisk's `strictrtp`. A re-INVITE that repeats the
signalled address keeps the established latch and does not reopen learning.
The signalled address reclaims a latch learned elsewhere. With nothing
signalled yet, the first valid packet still latches, and the latch is checked
again as soon as an address is signalled.

Unencrypted RTP can still lose a race during the setup-time learning window
to an off-path sender that completes probation before the real peer's first
packet arrives; a packet from the exact signalled address then takes the
latch back. SRTP or ICE closes this window.

Stricter policies are opt-in:

- `NatAware` learns plain RTP from another IP only when the signalled address
  is private, shared (CGNAT), link-local or unspecified;
- `SignalledOrAuthenticated` learns only the signalled IP or SRTP-authenticated
  sources;
- `SignalledIpOnly` learns only the signalled IP.

`Any` is the old first-packet-wins behaviour.

Set the policy with `SipRuntimeConfig::with_symmetric_rtp_latch_policy` in
rvoip-sip, `MediaSessionController::with_symmetric_rtp_latch_policy`,
`RtpSession::set_symmetric_rtp_latch_policy` or
`UdpRtpTransport::set_symmetric_rtp_latch_policy`.

Inbound SRTP now commits its replay window only after the source check, so a
replayed copy from another source no longer consumes the genuine packet's
index or passes rebinding probation. RTCP from unexpected sources, both on
the RTCP port and multiplexed, is now dropped before SRTCP or the session
sees it, so off-path RTCP (a BYE, for example) no longer ends the stream.
