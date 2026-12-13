//! Per-packet RTP taps for SIP calls.
//!
//! A test tool can watch every RTP packet of a call and change what the
//! call sends, to measure it or to degrade it on purpose. Give
//! [`Config::with_rtp_tap_provider`](crate::api::unified::Config::with_rtp_tap_provider)
//! (or [`EndpointBuilder::rtp_tap_provider`](crate::api::endpoint::EndpointBuilder::rtp_tap_provider))
//! an [`RtpTapProvider`]; it is asked once per call, when the call's media
//! session is created and before any media flows, which taps that call
//! gets.
//!
//! - The receive tap sees each received RTP packet once, in plaintext:
//!   after SRTP decryption and the source check.
//! - The send interceptor sees each sent RTP packet once, in plaintext:
//!   after its sequence number is assigned and before SRTP encryption, and
//!   can pass, drop, delay (and so reorder) or duplicate it.
//!
//! Both run inline on the media path and must return quickly.
//! [`RtpTapRecorder`] copies packets into a bounded queue for a consumer
//! elsewhere, counting what the queue could not take. With no provider (the
//! default) calls carry no taps and pay nothing for them.
//!
//! ```
//! use rvoip_sip::api::rtp_tap::{RtpPacketTaps, RtpTapRecorder};
//! use rvoip_sip::Config;
//!
//! let (recorder, _records) = RtpTapRecorder::new(4096, false);
//! let config = Config::local("tap", 5060).with_rtp_tap_provider(
//!     move |_call: &rvoip_sip::SessionId| -> Option<RtpPacketTaps> { Some(recorder.taps()) },
//! );
//! assert!(config.rtp_tap_provider.is_some());
//! ```

pub use rvoip_rtp_core::tap::{
    RtpPacketTaps, RtpReceiveTap, RtpSendInterceptor, RtpSendVerdict, RtpTapDirection,
    RtpTapPacket, RtpTapRecord, RtpTapRecorder, MAX_DELAYED_SENDS,
};

use crate::state_table::types::SessionId;

/// Chooses the RTP taps of each call; see the [module docs](self).
///
/// Implemented for every `Fn(&SessionId) -> Option<RtpPacketTaps>` closure.
pub trait RtpTapProvider: Send + Sync + 'static {
    /// The taps for `call`, or `None` for none. Called once per media
    /// session, before media flows.
    fn taps_for_call(&self, call: &SessionId) -> Option<RtpPacketTaps>;
}

impl<F> RtpTapProvider for F
where
    F: Fn(&SessionId) -> Option<RtpPacketTaps> + Send + Sync + 'static,
{
    fn taps_for_call(&self, call: &SessionId) -> Option<RtpPacketTaps> {
        self(call)
    }
}
