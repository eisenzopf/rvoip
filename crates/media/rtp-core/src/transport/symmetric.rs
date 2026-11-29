//! Symmetric-RTP destination learning with bounded rebinding.
//!
//! A peer behind NAT may send RTP from a different socket than the address in
//! SDP, so the receive path learns ("latches") the observed source and sends
//! outbound media back to it. Which source may set that first latch is the
//! [`SymmetricRtpLatchPolicy`]: by default the exact signalled address or a
//! source whose packets passed SRTP authentication at once, and any other
//! plain-RTP source only after a same-SSRC sequence probation. Learning
//! happens only while nothing is latched, which is at call setup and after
//! the signalled address really changes (Asterisk `strictrtp`-style): once
//! latched, another IP is never learned until signalling moves the media. A
//! source on the signalled IP always reclaims a latch learned from anywhere
//! else. Moving an established latch to another port of its IP is bounded
//! by [`SymmetricRtpPolicy`]: a short same-SSRC/sequence probation and a
//! maximum number of moves. This does not replace SRTP authentication (plain
//! RTP can still lose the setup-time race to an off-path sender who
//! completes probation first; SRTP or ICE closes that), but it keeps one
//! spoofed UDP packet, or any spoofed run shorter than probation, from
//! capturing a call at setup (the "RTP Bleed" class), and keeps an
//! established call from being redirected.

use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

/// Which inbound sources may set the initial symmetric-RTP latch.
///
/// The latch decides where outbound media goes, so whoever sets it receives
/// the call's audio. An off-path attacker who knows (or sprays) the local
/// media port can send packets before the real peer does; this policy decides
/// whether such a packet can capture the call.
///
/// The "signalled address" is the destination given to
/// [`UdpRtpTransport::set_remote_rtp_addr`] (the SDP or ICE address), or,
/// before that is called, the first destination outbound RTP was sent to.
/// Under every policy but [`Self::Any`]:
///
/// - a packet from exactly the signalled address latches at once, and later
///   reclaims a latch learned from any other source;
/// - a packet that passed SRTP authentication from the signalled IP latches
///   at once;
/// - plain RTP from another port of the signalled IP (a port-rewriting NAT)
///   latches after the same-SSRC sequence probation of
///   [`SymmetricRtpPolicy::probation_packets`] packets, which are not
///   delivered;
/// - learning happens only while nothing is latched: at call setup, and
///   again after [`UdpRtpTransport::set_remote_rtp_addr`] names a different
///   address. Repeating the signalled address (an unchanged re-INVITE) keeps
///   the established latch and does not reopen learning. Once latched, a
///   source on another IP is refused (unless
///   [`SymmetricRtpPolicy::allow_ip_change`] opts in to bounded rebinding).
///
/// [`UdpRtpTransport::set_remote_rtp_addr`]: crate::transport::UdpRtpTransport::set_remote_rtp_addr
///
/// The policy is set per transport with
/// [`UdpRtpTransport::set_symmetric_rtp_latch_policy`] (and through
/// `RtpSession`, media-core's `MediaSessionController` and rvoip-sip's
/// `Config`), separately from [`SymmetricRtpPolicy`], whose struct literal
/// stays unchanged.
///
/// [`UdpRtpTransport::set_symmetric_rtp_latch_policy`]: crate::transport::UdpRtpTransport::set_symmetric_rtp_latch_policy
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
#[non_exhaustive]
pub enum SymmetricRtpLatchPolicy {
    /// Latch only a source on the signalled IP. NAT'd peers whose public IP
    /// differs from their SDP address get no symmetric return path; their
    /// media is dropped until signalling names the address they send from.
    /// Use with ICE, or where every peer signals its real address.
    SignalledIpOnly,
    /// Latch a source on the signalled IP, or any source whose packet passed
    /// SRTP authentication with the negotiated keys. Plain RTP from any other
    /// IP is dropped.
    SignalledOrAuthenticated,
    /// The default. As [`Self::SignalledOrAuthenticated`], and in addition
    /// plain RTP from any other IP may latch, whatever the signalled address,
    /// once that source has completed the same-SSRC sequence probation of
    /// [`SymmetricRtpPolicy::probation_packets`] packets. Probation packets
    /// are not delivered, the first source in probation keeps the slot until
    /// [`SymmetricRtpPolicy::rebind_window`] passes (a source on the
    /// signalled IP displaces it), and a later packet from the signalled IP
    /// reclaims the latch. Learning is open only while nothing is latched
    /// (call setup, or after the signalled address changes), as with
    /// Asterisk's `strictrtp`: once latched, a source on any IP other than
    /// the latched and signalled ones is refused until signalling names a
    /// new address.
    ///
    /// A single spoofed packet, or any spoofed run shorter than probation,
    /// cannot capture the call. Plain RTP can still lose the setup-time race
    /// to an off-path sender who completes probation before the real peer's
    /// first packet arrives (a packet from the exact signalled address then
    /// reclaims the latch); SRTP or ICE closes that window, and
    /// [`Self::NatAware`] narrows it for deployments that want it.
    ///
    /// With nothing signalled at all (no SDP, ICE or send yet) there is no
    /// address to prefer and the first valid packet latches; the latch is
    /// re-evaluated as soon as an address is signalled, and that address
    /// reclaims it.
    #[default]
    LearnAtSetup,
    /// Stricter than [`Self::LearnAtSetup`]: plain RTP from another IP may
    /// latch (after the same probation) only when the signalled address
    /// cannot be the peer's real source (a private, shared/CGNAT,
    /// link-local or unspecified address: the peer is evidently behind
    /// NAT). Plain RTP from another IP when the signalled address is public
    /// is dropped, so a NAT'd peer that signals a public address it does not
    /// send from needs SRTP or ICE. Otherwise as [`Self::LearnAtSetup`].
    NatAware,
    /// Legacy behaviour: the first valid packet from any source latches.
    /// Vulnerable to latch hijack at call setup; use only where every peer
    /// is trusted or media is otherwise protected.
    Any,
}

/// A transport's [`SymmetricRtpLatchPolicy`], shared with its receive loops.
#[derive(Debug, Default)]
pub(crate) struct LatchPolicyCell(std::sync::atomic::AtomicU8);

impl LatchPolicyCell {
    pub(crate) fn load(&self) -> SymmetricRtpLatchPolicy {
        match self.0.load(std::sync::atomic::Ordering::Acquire) {
            1 => SymmetricRtpLatchPolicy::SignalledIpOnly,
            2 => SymmetricRtpLatchPolicy::SignalledOrAuthenticated,
            3 => SymmetricRtpLatchPolicy::Any,
            4 => SymmetricRtpLatchPolicy::NatAware,
            // 0 (the cell's `Default`) is the policy's default.
            _ => SymmetricRtpLatchPolicy::LearnAtSetup,
        }
    }

    pub(crate) fn store(&self, latch: SymmetricRtpLatchPolicy) {
        let encoded = match latch {
            SymmetricRtpLatchPolicy::LearnAtSetup => 0,
            SymmetricRtpLatchPolicy::SignalledIpOnly => 1,
            SymmetricRtpLatchPolicy::SignalledOrAuthenticated => 2,
            SymmetricRtpLatchPolicy::Any => 3,
            SymmetricRtpLatchPolicy::NatAware => 4,
        };
        self.0.store(encoded, std::sync::atomic::Ordering::Release);
    }
}

/// Policy for learning and rebinding a symmetric-RTP destination.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SymmetricRtpPolicy {
    /// Whether validated inbound RTP may update the outbound destination.
    pub enabled: bool,
    /// Permit a rebind to a different IP address. The default only permits a
    /// source-port change on the already-latched IP.
    pub allow_ip_change: bool,
    /// Consecutive packets required from a new source before it becomes the
    /// outbound destination (a rebind, or a probation latch under the
    /// [`SymmetricRtpLatchPolicy`]).
    pub probation_packets: u8,
    /// Maximum accepted destination changes after the initial latch.
    pub max_rebindings: u8,
    /// Maximum time allowed to complete one probation sequence.
    pub rebind_window: Duration,
    /// Largest forward RTP sequence-number jump accepted during probation.
    pub max_sequence_jump: u16,
}

impl Default for SymmetricRtpPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            allow_ip_change: false,
            probation_packets: 3,
            max_rebindings: 2,
            rebind_window: Duration::from_secs(2),
            max_sequence_jump: 512,
        }
    }
}

impl SymmetricRtpPolicy {
    /// A policy that never learns a destination from inbound RTP.
    pub const fn disabled() -> Self {
        Self {
            enabled: false,
            allow_ip_change: false,
            probation_packets: 1,
            max_rebindings: 0,
            rebind_window: Duration::from_secs(1),
            max_sequence_jump: 1,
        }
    }

    /// Validate bounds before a receive task is started.
    pub fn validate(self) -> Result<(), &'static str> {
        if self.probation_packets == 0 || self.probation_packets > 32 {
            return Err("symmetric RTP probation_packets must be between 1 and 32");
        }
        if self.rebind_window.is_zero() || self.rebind_window > Duration::from_secs(60) {
            return Err("symmetric RTP rebind_window must be greater than zero and at most 60s");
        }
        if self.max_sequence_jump == 0 || self.max_sequence_jump >= 0x8000 {
            return Err("symmetric RTP max_sequence_jump must be between 1 and 32767");
        }
        Ok(())
    }

    /// Permit authenticated deployments to opt into bounded IP changes.
    pub const fn with_ip_change(mut self, enabled: bool) -> Self {
        self.allow_ip_change = enabled;
        self
    }
}

/// Aggregate-only diagnostics. No peer address, SSRC, token, or session ID is
/// exposed, so this snapshot is safe to include in operational diagnostics.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SymmetricRtpDiagnostics {
    pub destination_learned: bool,
    pub accepted_rebindings: u64,
    pub probation_packets: u64,
    pub rejected_packets: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SymmetricRtpDecision {
    Accept,
    LatchInitial,
    Probation,
    Rebind,
    Reject,
}

/// Why the current latch was accepted.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LatchTrust {
    /// The exact signalled address, an SRTP-authenticated source on the
    /// signalled IP, or a bounded rebind from one of those.
    Signalled,
    /// Plain RTP from another port of the signalled IP, after probation.
    /// The exact signalled address reclaims it.
    SignalledIp,
    /// Anything else: SRTP-authenticated from another IP, other-IP probation,
    /// nothing signalled, or the legacy first-packet latch. The signalled IP
    /// reclaims it.
    Learned,
}

#[derive(Clone, Copy, Debug)]
struct LatchedSource {
    address: SocketAddr,
    ssrc: u32,
    last_sequence: u16,
    trust: LatchTrust,
}

#[derive(Clone, Copy, Debug)]
struct RebindCandidate {
    address: SocketAddr,
    ssrc: u32,
    last_sequence: u16,
    packets: u8,
    started_at: Instant,
}

/// Canonical form of an IP for comparison (an IPv4-mapped IPv6 address
/// equals its IPv4 form).
fn canonical_ip(ip: IpAddr) -> IpAddr {
    ip.to_canonical()
}

/// Whether `ip` cannot be a public source address: a peer that signals it and
/// sends from elsewhere is evidently behind NAT: private (RFC 1918), shared
/// address space (RFC 6598, CGNAT), link-local and unspecified IPv4, and
/// unspecified, unique-local and link-local IPv6. Loopback is not included.
pub(crate) fn signalled_ip_is_unroutable(ip: IpAddr) -> bool {
    match canonical_ip(ip) {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || (a == 100 && (64..=127).contains(&b))
        }
        IpAddr::V6(v6) => {
            let first = v6.segments()[0];
            v6.is_unspecified() || (first & 0xfe00) == 0xfc00 || (first & 0xffc0) == 0xfe80
        }
    }
}

pub(crate) struct SymmetricRtpLearner {
    policy: SymmetricRtpPolicy,
    /// Which sources may set the initial latch (this generation's).
    latch: SymmetricRtpLatchPolicy,
    /// The signalled RTP destination this latch generation belongs to.
    signalled: Option<SocketAddr>,
    latched: Option<LatchedSource>,
    candidate: Option<RebindCandidate>,
    rebindings: u8,
}

impl SymmetricRtpLearner {
    pub(crate) fn new(policy: SymmetricRtpPolicy) -> Self {
        Self {
            policy,
            latch: SymmetricRtpLatchPolicy::default(),
            signalled: None,
            latched: None,
            candidate: None,
            rebindings: 0,
        }
    }

    /// Start a fresh latch generation for the signalled destination
    /// `signalled` (`None`: nothing signalled yet) under `latch`.
    pub(crate) fn reset(&mut self, signalled: Option<SocketAddr>, latch: SymmetricRtpLatchPolicy) {
        self.signalled = signalled;
        self.latch = latch;
        self.latched = None;
        self.candidate = None;
        self.rebindings = 0;
    }

    /// Whether `source` is exactly the signalled address.
    fn is_signalled(&self, source: SocketAddr) -> bool {
        self.signalled.is_some_and(|signalled| {
            signalled.port() == source.port()
                && canonical_ip(signalled.ip()) == canonical_ip(source.ip())
        })
    }

    fn on_signalled_ip(&self, source: SocketAddr) -> bool {
        self.signalled
            .is_some_and(|signalled| canonical_ip(signalled.ip()) == canonical_ip(source.ip()))
    }

    fn latch(
        &mut self,
        source: SocketAddr,
        ssrc: u32,
        sequence: u16,
        trust: LatchTrust,
    ) -> SymmetricRtpDecision {
        self.latched = Some(LatchedSource {
            address: source,
            ssrc,
            last_sequence: sequence,
            trust,
        });
        self.candidate = None;
        SymmetricRtpDecision::LatchInitial
    }

    /// One packet that passed every earlier check (SRTP authentication when
    /// a receive context is installed: `authenticated`).
    pub(crate) fn observe(
        &mut self,
        source: SocketAddr,
        ssrc: u32,
        sequence: u16,
        authenticated: bool,
        now: Instant,
    ) -> SymmetricRtpDecision {
        if !self.policy.enabled {
            return SymmetricRtpDecision::Accept;
        }

        let Some(mut latched) = self.latched else {
            return self.observe_unlatched(source, ssrc, sequence, authenticated, now);
        };

        if source == latched.address {
            // A packet from the established source wins over an in-progress
            // candidate. Legitimate SSRC changes are learned only on that
            // established tuple.
            latched.ssrc = ssrc;
            latched.last_sequence = sequence;
            self.latched = Some(latched);
            self.candidate = None;
            return SymmetricRtpDecision::Accept;
        }

        if self.latch != SymmetricRtpLatchPolicy::Any
            && ((latched.trust != LatchTrust::Signalled && self.is_signalled(source))
                || (latched.trust == LatchTrust::Learned && self.on_signalled_ip(source)))
        {
            // The peer signalling named reclaims a latch learned anywhere
            // else (a NAT guess, or a sender who got there first): the exact
            // signalled address over any probation or learned latch, the
            // signalled IP over a latch from another IP. Outbound media then
            // goes where signalling said it should. Not counted against
            // `max_rebindings`.
            let trust = if self.is_signalled(source) {
                LatchTrust::Signalled
            } else {
                LatchTrust::SignalledIp
            };
            self.latched = Some(LatchedSource {
                address: source,
                ssrc,
                last_sequence: sequence,
                trust,
            });
            self.candidate = None;
            return SymmetricRtpDecision::Rebind;
        }

        if self.rebindings >= self.policy.max_rebindings
            || (!self.policy.allow_ip_change
                && canonical_ip(source.ip()) != canonical_ip(latched.address.ip()))
            || ssrc != latched.ssrc
        {
            self.candidate = None;
            return SymmetricRtpDecision::Reject;
        }

        let candidate = match self.candidate {
            Some(candidate)
                if candidate.address == source
                    && candidate.ssrc == ssrc
                    && now.duration_since(candidate.started_at) <= self.policy.rebind_window =>
            {
                candidate
            }
            _ => {
                let delta = sequence.wrapping_sub(latched.last_sequence);
                if delta == 0 || delta > self.policy.max_sequence_jump {
                    self.candidate = None;
                    return SymmetricRtpDecision::Reject;
                }
                let candidate = RebindCandidate {
                    address: source,
                    ssrc,
                    last_sequence: sequence,
                    packets: 1,
                    started_at: now,
                };
                if self.policy.probation_packets == 1 {
                    self.accept_candidate(candidate, latched.trust);
                    return SymmetricRtpDecision::Rebind;
                }
                self.candidate = Some(candidate);
                return SymmetricRtpDecision::Probation;
            }
        };

        let delta = sequence.wrapping_sub(candidate.last_sequence);
        if delta == 0 || delta > self.policy.max_sequence_jump {
            self.candidate = None;
            return SymmetricRtpDecision::Reject;
        }

        let candidate = RebindCandidate {
            last_sequence: sequence,
            packets: candidate.packets.saturating_add(1),
            ..candidate
        };
        if candidate.packets >= self.policy.probation_packets {
            self.accept_candidate(candidate, latched.trust);
            SymmetricRtpDecision::Rebind
        } else {
            self.candidate = Some(candidate);
            SymmetricRtpDecision::Probation
        }
    }

    /// The initial latch, under the configured [`SymmetricRtpLatchPolicy`].
    fn observe_unlatched(
        &mut self,
        source: SocketAddr,
        ssrc: u32,
        sequence: u16,
        authenticated: bool,
        now: Instant,
    ) -> SymmetricRtpDecision {
        use SymmetricRtpLatchPolicy as Latch;
        let latch = self.latch;
        if latch == Latch::Any {
            return self.latch(source, ssrc, sequence, LatchTrust::Learned);
        }
        // The exact signalled address is the peer signalling named.
        if self.is_signalled(source) {
            return self.latch(source, ssrc, sequence, LatchTrust::Signalled);
        }
        // Nothing signalled yet (no SDP, no ICE, no send): there is no
        // address to prefer, so the first valid packet latches as before.
        // The latch is re-evaluated under this policy as soon as an address
        // is signalled, and that address reclaims it.
        if self.signalled.is_none() && matches!(latch, Latch::LearnAtSetup | Latch::NatAware) {
            return self.latch(source, ssrc, sequence, LatchTrust::Learned);
        }
        let on_signalled_ip = self.on_signalled_ip(source);
        if authenticated
            && (on_signalled_ip
                || matches!(
                    latch,
                    Latch::SignalledOrAuthenticated | Latch::LearnAtSetup | Latch::NatAware
                ))
        {
            let trust = if on_signalled_ip {
                LatchTrust::Signalled
            } else {
                LatchTrust::Learned
            };
            return self.latch(source, ssrc, sequence, trust);
        }
        // Plain RTP from another IP: the default learns it after probation;
        // the NAT-aware policy only when the signalled address cannot be the
        // peer's real source.
        let learns_other_ip = match latch {
            Latch::LearnAtSetup => true,
            Latch::NatAware => self
                .signalled
                .is_some_and(|signalled| signalled_ip_is_unroutable(signalled.ip())),
            _ => false,
        };
        if !on_signalled_ip && !learns_other_ip {
            self.candidate = None;
            return SymmetricRtpDecision::Reject;
        }

        // Plain RTP from another port of the signalled IP (a port-rewriting
        // NAT, or another process on that host), or from another IP: no
        // cryptographic proof is possible, so require a same-SSRC,
        // sequence-plausible run first. The first source in probation keeps
        // the slot until its window passes, so a second sender cannot keep
        // restarting it, except that a source on the signalled IP displaces
        // a run from anywhere else.
        let continuing = match self.candidate {
            Some(candidate)
                if now.duration_since(candidate.started_at) <= self.policy.rebind_window =>
            {
                if candidate.address != source {
                    if on_signalled_ip && !self.on_signalled_ip(candidate.address) {
                        None
                    } else {
                        return SymmetricRtpDecision::Reject;
                    }
                } else {
                    let delta = sequence.wrapping_sub(candidate.last_sequence);
                    (candidate.ssrc == ssrc && delta != 0 && delta <= self.policy.max_sequence_jump)
                        .then_some(candidate)
                }
            }
            _ => None,
        };
        let candidate = match continuing {
            Some(candidate) => RebindCandidate {
                last_sequence: sequence,
                packets: candidate.packets.saturating_add(1),
                ..candidate
            },
            // A new source, an expired run, or a broken sequence restarts.
            None => RebindCandidate {
                address: source,
                ssrc,
                last_sequence: sequence,
                packets: 1,
                started_at: now,
            },
        };
        if candidate.packets >= self.policy.probation_packets {
            let trust = if on_signalled_ip {
                LatchTrust::SignalledIp
            } else {
                LatchTrust::Learned
            };
            self.latch(source, ssrc, sequence, trust)
        } else {
            self.candidate = Some(candidate);
            SymmetricRtpDecision::Probation
        }
    }

    fn accept_candidate(&mut self, candidate: RebindCandidate, trust: LatchTrust) {
        self.latched = Some(LatchedSource {
            address: candidate.address,
            ssrc: candidate.ssrc,
            last_sequence: candidate.last_sequence,
            trust,
        });
        self.candidate = None;
        self.rebindings = self.rebindings.saturating_add(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(ip: [u8; 4], port: u16) -> SocketAddr {
        SocketAddr::from((ip, port))
    }

    /// A learner whose signalled destination is `signalled`.
    fn learner(policy: SymmetricRtpPolicy, signalled: SocketAddr) -> SymmetricRtpLearner {
        let mut learner = SymmetricRtpLearner::new(policy);
        learner.reset(Some(signalled), SymmetricRtpLatchPolicy::default());
        learner
    }

    /// A default-policy learner with nothing signalled, under `latch`.
    fn unsignalled(latch: SymmetricRtpLatchPolicy) -> SymmetricRtpLearner {
        let mut learner = SymmetricRtpLearner::new(SymmetricRtpPolicy::default());
        learner.reset(None, latch);
        learner
    }

    #[test]
    fn rebind_requires_probation_and_preserves_same_ip_by_default() {
        let now = Instant::now();
        let original = addr([192, 0, 2, 10], 20_000);
        let rebound = addr([192, 0, 2, 10], 30_000);
        let mut learner = learner(SymmetricRtpPolicy::default(), original);

        assert_eq!(
            learner.observe(original, 7, 100, false, now),
            SymmetricRtpDecision::LatchInitial
        );
        assert_eq!(
            learner.observe(rebound, 7, 101, false, now),
            SymmetricRtpDecision::Probation
        );
        assert_eq!(
            learner.observe(rebound, 7, 102, false, now),
            SymmetricRtpDecision::Probation
        );
        assert_eq!(
            learner.observe(rebound, 7, 103, false, now),
            SymmetricRtpDecision::Rebind
        );
        assert_eq!(
            learner.observe(rebound, 7, 104, false, now),
            SymmetricRtpDecision::Accept
        );
    }

    #[test]
    fn different_ip_ssrc_and_large_jump_are_rejected() {
        let now = Instant::now();
        let original = addr([192, 0, 2, 10], 20_000);
        let mut learner = learner(SymmetricRtpPolicy::default(), original);
        assert_eq!(
            learner.observe(original, 7, 100, false, now),
            SymmetricRtpDecision::LatchInitial
        );
        assert_eq!(
            learner.observe(addr([198, 51, 100, 1], 20_001), 7, 101, false, now),
            SymmetricRtpDecision::Reject
        );
        assert_eq!(
            learner.observe(addr([192, 0, 2, 10], 20_001), 8, 101, false, now),
            SymmetricRtpDecision::Reject
        );
        assert_eq!(
            learner.observe(addr([192, 0, 2, 10], 20_001), 7, 10_000, false, now),
            SymmetricRtpDecision::Reject
        );
    }

    #[test]
    fn established_source_cancels_spoof_candidate() {
        let now = Instant::now();
        let original = addr([192, 0, 2, 10], 20_000);
        let candidate = addr([192, 0, 2, 10], 20_001);
        let mut learner = learner(SymmetricRtpPolicy::default(), original);
        learner.observe(original, 7, 100, false, now);
        assert_eq!(
            learner.observe(candidate, 7, 101, false, now),
            SymmetricRtpDecision::Probation
        );
        assert_eq!(
            learner.observe(original, 7, 101, false, now),
            SymmetricRtpDecision::Accept
        );
        assert_eq!(
            learner.observe(candidate, 7, 102, false, now),
            SymmetricRtpDecision::Probation
        );
    }

    /// Latch hijack at setup under the default: one spoofed packet, or any
    /// run shorter than probation, cannot set the initial latch (the RTP
    /// Bleed class); the signalled peer then latches at once, and the
    /// attacker is refused once the learning window has closed.
    #[test]
    fn an_unsignalled_first_packet_cannot_latch_under_the_default() {
        let now = Instant::now();
        let peer = addr([198, 51, 100, 20], 40_000);
        let attacker = addr([203, 0, 113, 66], 50_000);
        let mut learner = learner(SymmetricRtpPolicy::default(), peer);
        for seq in 1..u16::from(SymmetricRtpPolicy::default().probation_packets) {
            assert_eq!(
                learner.observe(attacker, 0xbad, seq, false, now),
                SymmetricRtpDecision::Probation,
                "seq {seq}"
            );
        }
        assert_eq!(
            learner.observe(peer, 0x600d, 100, false, now),
            SymmetricRtpDecision::LatchInitial
        );
        for seq in 3..=12 {
            assert_eq!(
                learner.observe(attacker, 0x600d, 98 + seq, false, now),
                SymmetricRtpDecision::Reject,
                "seq {seq}"
            );
        }
    }

    /// The strict policies refuse an unsignalled plain-RTP source outright
    /// (here with a public signalled address), however long its run.
    #[test]
    fn an_unsignalled_source_cannot_latch_under_the_strict_policies() {
        let now = Instant::now();
        let peer = addr([198, 51, 100, 20], 40_000);
        let attacker = addr([203, 0, 113, 66], 50_000);
        for latch in [
            SymmetricRtpLatchPolicy::SignalledIpOnly,
            SymmetricRtpLatchPolicy::SignalledOrAuthenticated,
            SymmetricRtpLatchPolicy::NatAware,
        ] {
            let mut learner = learner_with(latch, peer);
            for seq in 1..=10 {
                assert_eq!(
                    learner.observe(attacker, 0xbad, seq, false, now),
                    SymmetricRtpDecision::Reject,
                    "{latch:?} seq {seq}"
                );
            }
            assert_eq!(
                learner.observe(peer, 0x600d, 100, false, now),
                SymmetricRtpDecision::LatchInitial,
                "{latch:?}"
            );
            assert_eq!(
                learner.observe(attacker, 0xbad, 11, false, now),
                SymmetricRtpDecision::Reject,
                "{latch:?}"
            );
        }
        // The legacy option is one setting away and keeps the old behaviour.
        let mut legacy = learner_with(SymmetricRtpLatchPolicy::Any, peer);
        assert_eq!(
            legacy.observe(attacker, 0xbad, 1, false, now),
            SymmetricRtpDecision::LatchInitial
        );
    }

    /// A port-rewriting NAT keeps the signalled IP: plain RTP latches after
    /// probation (an unsignalled run cannot hold the slot against it), and
    /// authenticated SRTP at once. The exact signalled address still
    /// reclaims the latch.
    #[test]
    fn another_port_of_the_signalled_ip_latches_after_probation() {
        let now = Instant::now();
        let signalled = addr([198, 51, 100, 20], 40_000);
        let mapped = addr([198, 51, 100, 20], 61_234);
        for latch in [
            SymmetricRtpLatchPolicy::SignalledIpOnly,
            SymmetricRtpLatchPolicy::SignalledOrAuthenticated,
            SymmetricRtpLatchPolicy::LearnAtSetup,
            SymmetricRtpLatchPolicy::NatAware,
        ] {
            let mut learner = learner_with(latch, signalled);
            assert_eq!(
                learner.observe(mapped, 7, 1, false, now),
                SymmetricRtpDecision::Probation
            );
            assert_eq!(
                learner.observe(mapped, 7, 2, false, now),
                SymmetricRtpDecision::Probation
            );
            assert_eq!(
                learner.observe(mapped, 7, 3, false, now),
                SymmetricRtpDecision::LatchInitial
            );
            assert_eq!(
                learner.observe(signalled, 9, 70, false, now),
                SymmetricRtpDecision::Rebind,
                "{latch:?}"
            );

            let mut secure = learner_with(latch, signalled);
            assert_eq!(
                secure.observe(mapped, 7, 1, true, now),
                SymmetricRtpDecision::LatchInitial
            );
        }

        // A run from a private-SDP peer's unsignalled source yields to the
        // signalled IP.
        let private_sdp = addr([10, 0, 0, 5], 4_000);
        let mut learner = learner(SymmetricRtpPolicy::default(), private_sdp);
        assert_eq!(
            learner.observe(addr([203, 0, 113, 9], 1), 7, 1, false, now),
            SymmetricRtpDecision::Probation
        );
        assert_eq!(
            learner.observe(addr([10, 0, 0, 5], 4_002), 8, 1, false, now),
            SymmetricRtpDecision::Probation
        );
        assert_eq!(
            learner.observe(addr([203, 0, 113, 9], 1), 7, 2, false, now),
            SymmetricRtpDecision::Reject
        );
    }

    /// A NAT'd SRTP peer: an authenticated packet from any source latches.
    #[test]
    fn an_authenticated_packet_latches_from_an_unsignalled_source() {
        let now = Instant::now();
        let signalled = addr([198, 51, 100, 20], 40_000);
        let nat = addr([203, 0, 113, 9], 1_024);
        let mut learner = learner(SymmetricRtpPolicy::default(), signalled);
        assert_eq!(
            learner.observe(nat, 7, 1, true, now),
            SymmetricRtpDecision::LatchInitial
        );
        let mut strict = learner_with(SymmetricRtpLatchPolicy::SignalledIpOnly, signalled);
        assert_eq!(
            strict.observe(nat, 7, 1, true, now),
            SymmetricRtpDecision::Reject
        );
    }

    fn learner_with(latch: SymmetricRtpLatchPolicy, signalled: SocketAddr) -> SymmetricRtpLearner {
        let mut learner = SymmetricRtpLearner::new(SymmetricRtpPolicy::default());
        learner.reset(Some(signalled), latch);
        learner
    }

    /// A NAT'd plain-RTP peer that signalled a private address latches after
    /// probation, under the default and the NAT-aware policy; with a public
    /// signalled address only the default learns it.
    #[test]
    fn plain_rtp_from_a_peer_with_a_private_sdp_address_latches_after_probation() {
        let now = Instant::now();
        let private_sdp = addr([192, 168, 1, 10], 4_000);
        let nat = addr([203, 0, 113, 9], 1_024);
        let mut learner = learner(SymmetricRtpPolicy::default(), private_sdp);
        assert_eq!(
            learner.observe(nat, 7, 1, false, now),
            SymmetricRtpDecision::Probation
        );
        // A second source cannot take over or restart the run.
        assert_eq!(
            learner.observe(addr([203, 0, 113, 66], 9), 8, 1, false, now),
            SymmetricRtpDecision::Reject
        );
        assert_eq!(
            learner.observe(nat, 7, 2, false, now),
            SymmetricRtpDecision::Probation
        );
        assert_eq!(
            learner.observe(nat, 7, 3, false, now),
            SymmetricRtpDecision::LatchInitial
        );
        assert_eq!(
            learner.observe(nat, 7, 4, false, now),
            SymmetricRtpDecision::Accept
        );

        let mut nat_aware = learner_with(SymmetricRtpLatchPolicy::NatAware, private_sdp);
        for seq in 1..=2 {
            assert_eq!(
                nat_aware.observe(nat, 7, seq, false, now),
                SymmetricRtpDecision::Probation
            );
        }
        assert_eq!(
            nat_aware.observe(nat, 7, 3, false, now),
            SymmetricRtpDecision::LatchInitial
        );

        let public_sdp = addr([198, 51, 100, 20], 40_000);
        let mut public = self::learner(SymmetricRtpPolicy::default(), public_sdp);
        for seq in 1..=2 {
            assert_eq!(
                public.observe(nat, 7, seq, false, now),
                SymmetricRtpDecision::Probation
            );
        }
        assert_eq!(
            public.observe(nat, 7, 3, false, now),
            SymmetricRtpDecision::LatchInitial
        );

        let mut strict = learner_with(SymmetricRtpLatchPolicy::NatAware, public_sdp);
        for seq in 1..=5 {
            assert_eq!(
                strict.observe(nat, 7, seq, false, now),
                SymmetricRtpDecision::Reject
            );
        }
    }

    /// Learning is closed once latched: a source on another IP, however
    /// long and sequence-plausible its run, is not learned while the
    /// signalled address stays the same (a repeated signalled address keeps
    /// the generation), and is learned after probation once signalling
    /// names a different address (a new generation).
    #[test]
    fn a_source_change_after_the_latch_waits_for_a_signalled_address_change() {
        let now = Instant::now();
        let signalled = addr([198, 51, 100, 20], 40_000);
        let moved = addr([203, 0, 113, 9], 1_024);
        let mut learner = learner(SymmetricRtpPolicy::default(), signalled);
        assert_eq!(
            learner.observe(signalled, 7, 1, false, now),
            SymmetricRtpDecision::LatchInitial
        );
        for seq in 2..=20 {
            assert_eq!(
                learner.observe(moved, 7, seq, false, now),
                SymmetricRtpDecision::Reject,
                "seq {seq}"
            );
        }

        // Signalling moves the media: a new generation learns again.
        learner.reset(
            Some(addr([198, 51, 100, 30], 40_000)),
            SymmetricRtpLatchPolicy::default(),
        );
        for seq in 21..=22 {
            assert_eq!(
                learner.observe(moved, 7, seq, false, now),
                SymmetricRtpDecision::Probation
            );
        }
        assert_eq!(
            learner.observe(moved, 7, 23, false, now),
            SymmetricRtpDecision::LatchInitial
        );
    }

    /// An expired probation run gives the slot to the next source.
    #[test]
    fn an_expired_probation_run_frees_the_slot() {
        let start = Instant::now();
        let mut learner = learner(SymmetricRtpPolicy::default(), addr([10, 0, 0, 5], 4_000));
        let first = addr([203, 0, 113, 9], 1_024);
        let second = addr([203, 0, 113, 10], 1_024);
        assert_eq!(
            learner.observe(first, 7, 1, false, start),
            SymmetricRtpDecision::Probation
        );
        let later = start + Duration::from_secs(3);
        assert_eq!(
            learner.observe(second, 9, 50, false, later),
            SymmetricRtpDecision::Probation
        );
        assert_eq!(
            learner.observe(first, 7, 2, false, later),
            SymmetricRtpDecision::Reject
        );
    }

    /// Whoever won a learned latch, a packet from the signalled IP reclaims
    /// it, and the learned source is rejected afterwards.
    #[test]
    fn the_signalled_ip_reclaims_a_learned_latch() {
        let now = Instant::now();
        let private_sdp = addr([10, 0, 0, 5], 4_000);
        let squatter = addr([203, 0, 113, 66], 1_000);
        let mut learner = learner(SymmetricRtpPolicy::default(), private_sdp);
        for seq in 1..=3 {
            learner.observe(squatter, 0xbad, seq, false, now);
        }
        assert_eq!(
            learner.observe(squatter, 0xbad, 4, false, now),
            SymmetricRtpDecision::Accept
        );
        assert_eq!(
            learner.observe(private_sdp, 0x600d, 900, false, now),
            SymmetricRtpDecision::Rebind
        );
        assert_eq!(
            learner.observe(squatter, 0xbad, 5, false, now),
            SymmetricRtpDecision::Reject
        );
        assert_eq!(
            learner.observe(private_sdp, 0x600d, 901, false, now),
            SymmetricRtpDecision::Accept
        );
    }

    /// With nothing signalled the default latches the first source (there is
    /// nothing to prefer); the strict policies wait for signalling or
    /// authentication. A later signalled address reclaims the latch.
    #[test]
    fn nothing_signalled() {
        let now = Instant::now();
        let source = addr([203, 0, 113, 9], 1_024);
        let mut learner = SymmetricRtpLearner::new(SymmetricRtpPolicy::default());
        assert_eq!(
            learner.observe(source, 7, 1, false, now),
            SymmetricRtpDecision::LatchInitial
        );
        let mut nat_aware = unsignalled(SymmetricRtpLatchPolicy::NatAware);
        assert_eq!(
            nat_aware.observe(source, 7, 1, false, now),
            SymmetricRtpDecision::LatchInitial
        );
        let mut strict = unsignalled(SymmetricRtpLatchPolicy::SignalledOrAuthenticated);
        assert_eq!(
            strict.observe(source, 7, 1, false, now),
            SymmetricRtpDecision::Reject
        );
        assert_eq!(
            strict.observe(source, 7, 2, true, now),
            SymmetricRtpDecision::LatchInitial
        );
        let mut only = unsignalled(SymmetricRtpLatchPolicy::SignalledIpOnly);
        assert_eq!(
            only.observe(source, 7, 1, true, now),
            SymmetricRtpDecision::Reject
        );
    }

    /// The exact signalled address that moved away by a bounded rebind goes
    /// through probation to come back (it is no reclaim).
    #[test]
    fn a_rebind_away_from_the_exact_signalled_address_is_not_undone_by_it() {
        let now = Instant::now();
        let original = addr([192, 0, 2, 10], 20_000);
        let rebound = addr([192, 0, 2, 10], 30_000);
        let mut learner = learner(SymmetricRtpPolicy::default(), original);
        learner.observe(original, 7, 1, false, now);
        for seq in 2..=4 {
            learner.observe(rebound, 7, seq, false, now);
        }
        assert_eq!(
            learner.observe(original, 7, 5, false, now),
            SymmetricRtpDecision::Probation
        );
    }

    #[test]
    fn unroutable_signalled_addresses() {
        for ip in [
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "100.64.0.1",
            "100.127.255.255",
            "169.254.1.1",
            "0.0.0.0",
            "fd00::1",
            "fe80::1",
            "::",
            "::ffff:192.168.1.1",
        ] {
            assert!(signalled_ip_is_unroutable(ip.parse().unwrap()), "{ip}");
        }
        for ip in [
            "198.51.100.1",
            "8.8.8.8",
            "100.128.0.1",
            "127.0.0.1",
            "2001:db8::1",
            "::1",
        ] {
            assert!(!signalled_ip_is_unroutable(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn ipv4_mapped_sources_match_the_signalled_ipv4() {
        let now = Instant::now();
        let mut learner = learner_with(
            SymmetricRtpLatchPolicy::SignalledIpOnly,
            addr([198, 51, 100, 20], 4_000),
        );
        let mapped: SocketAddr = "[::ffff:198.51.100.20]:4000".parse().unwrap();
        assert_eq!(
            learner.observe(mapped, 7, 1, false, now),
            SymmetricRtpDecision::LatchInitial
        );
    }

    #[test]
    fn the_policy_cell_round_trips_every_policy() {
        let cell = LatchPolicyCell::default();
        assert_eq!(cell.load(), SymmetricRtpLatchPolicy::default());
        assert_eq!(cell.load(), SymmetricRtpLatchPolicy::LearnAtSetup);
        for latch in [
            SymmetricRtpLatchPolicy::SignalledIpOnly,
            SymmetricRtpLatchPolicy::SignalledOrAuthenticated,
            SymmetricRtpLatchPolicy::LearnAtSetup,
            SymmetricRtpLatchPolicy::NatAware,
            SymmetricRtpLatchPolicy::Any,
        ] {
            cell.store(latch);
            assert_eq!(cell.load(), latch);
        }
    }
}
