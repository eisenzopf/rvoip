//! ITU-T Q.850 cause values for the RFC 3326 `Reason` header.
//!
//! Carriers and PSTN gateways report why a call ended with
//! `Reason: Q.850;cause=<n>`, often next to a `SIP` value in the same header
//! (RFC 3326 §2, RFC 6432 for responses). This module names the common cause
//! values so applications don't need magic numbers.
//!
//! # Examples
//!
//! ```
//! use rvoip_sip_core::types::q850;
//! use rvoip_sip_core::types::reason::Reason;
//!
//! let reason = Reason::q850(q850::USER_BUSY, None::<String>);
//! assert_eq!(reason.to_string(), "Q.850 ;cause=17");
//! assert_eq!(q850::cause_name(reason.cause()), Some("user busy"));
//! ```

/// The `protocol` token for Q.850 values in a `Reason` header.
pub const PROTOCOL: &str = "Q.850";

/// Cause 1: unallocated (unassigned) number.
pub const UNALLOCATED_NUMBER: u16 = 1;
/// Cause 2: no route to specified transit network.
pub const NO_ROUTE_TO_TRANSIT_NETWORK: u16 = 2;
/// Cause 3: no route to destination.
pub const NO_ROUTE_TO_DESTINATION: u16 = 3;
/// Cause 16: normal call clearing.
pub const NORMAL_CLEARING: u16 = 16;
/// Cause 17: user busy.
pub const USER_BUSY: u16 = 17;
/// Cause 18: no user responding.
pub const NO_USER_RESPONDING: u16 = 18;
/// Cause 19: no answer from user (user alerted).
pub const NO_ANSWER: u16 = 19;
/// Cause 20: subscriber absent.
pub const SUBSCRIBER_ABSENT: u16 = 20;
/// Cause 21: call rejected.
pub const CALL_REJECTED: u16 = 21;
/// Cause 22: number changed.
pub const NUMBER_CHANGED: u16 = 22;
/// Cause 26: non-selected user clearing.
pub const NON_SELECTED_USER_CLEARING: u16 = 26;
/// Cause 27: destination out of order.
pub const DESTINATION_OUT_OF_ORDER: u16 = 27;
/// Cause 28: invalid number format (address incomplete).
pub const INVALID_NUMBER_FORMAT: u16 = 28;
/// Cause 29: facility rejected.
pub const FACILITY_REJECTED: u16 = 29;
/// Cause 31: normal, unspecified.
pub const NORMAL_UNSPECIFIED: u16 = 31;
/// Cause 34: no circuit/channel available.
pub const NO_CIRCUIT_AVAILABLE: u16 = 34;
/// Cause 38: network out of order.
pub const NETWORK_OUT_OF_ORDER: u16 = 38;
/// Cause 41: temporary failure.
pub const TEMPORARY_FAILURE: u16 = 41;
/// Cause 42: switching equipment congestion.
pub const SWITCHING_EQUIPMENT_CONGESTION: u16 = 42;
/// Cause 44: requested circuit/channel not available.
pub const REQUESTED_CIRCUIT_NOT_AVAILABLE: u16 = 44;
/// Cause 47: resource unavailable, unspecified.
pub const RESOURCE_UNAVAILABLE: u16 = 47;
/// Cause 55: incoming calls barred within closed user group.
pub const INCOMING_CALLS_BARRED_WITHIN_CUG: u16 = 55;
/// Cause 57: bearer capability not authorized.
pub const BEARER_CAPABILITY_NOT_AUTHORIZED: u16 = 57;
/// Cause 58: bearer capability not presently available.
pub const BEARER_CAPABILITY_NOT_AVAILABLE: u16 = 58;
/// Cause 65: bearer capability not implemented.
pub const BEARER_CAPABILITY_NOT_IMPLEMENTED: u16 = 65;
/// Cause 79: service or option not implemented, unspecified.
pub const SERVICE_NOT_IMPLEMENTED: u16 = 79;
/// Cause 87: user not member of closed user group.
pub const USER_NOT_MEMBER_OF_CUG: u16 = 87;
/// Cause 88: incompatible destination.
pub const INCOMPATIBLE_DESTINATION: u16 = 88;
/// Cause 102: recovery on timer expiry.
pub const RECOVERY_ON_TIMER_EXPIRY: u16 = 102;
/// Cause 111: protocol error, unspecified.
pub const PROTOCOL_ERROR: u16 = 111;
/// Cause 127: interworking, unspecified.
pub const INTERWORKING: u16 = 127;

/// Short lower-case name of a Q.850 cause value named in this module, or
/// `None` for any other value.
///
/// The name is stable and safe to log; it never comes from message data.
pub fn cause_name(cause: u16) -> Option<&'static str> {
    Some(match cause {
        UNALLOCATED_NUMBER => "unallocated number",
        NO_ROUTE_TO_TRANSIT_NETWORK => "no route to transit network",
        NO_ROUTE_TO_DESTINATION => "no route to destination",
        NORMAL_CLEARING => "normal clearing",
        USER_BUSY => "user busy",
        NO_USER_RESPONDING => "no user responding",
        NO_ANSWER => "no answer",
        SUBSCRIBER_ABSENT => "subscriber absent",
        CALL_REJECTED => "call rejected",
        NUMBER_CHANGED => "number changed",
        NON_SELECTED_USER_CLEARING => "non-selected user clearing",
        DESTINATION_OUT_OF_ORDER => "destination out of order",
        INVALID_NUMBER_FORMAT => "invalid number format",
        FACILITY_REJECTED => "facility rejected",
        NORMAL_UNSPECIFIED => "normal, unspecified",
        NO_CIRCUIT_AVAILABLE => "no circuit available",
        NETWORK_OUT_OF_ORDER => "network out of order",
        TEMPORARY_FAILURE => "temporary failure",
        SWITCHING_EQUIPMENT_CONGESTION => "switching equipment congestion",
        REQUESTED_CIRCUIT_NOT_AVAILABLE => "requested circuit not available",
        RESOURCE_UNAVAILABLE => "resource unavailable",
        INCOMING_CALLS_BARRED_WITHIN_CUG => "incoming calls barred within closed user group",
        BEARER_CAPABILITY_NOT_AUTHORIZED => "bearer capability not authorized",
        BEARER_CAPABILITY_NOT_AVAILABLE => "bearer capability not available",
        BEARER_CAPABILITY_NOT_IMPLEMENTED => "bearer capability not implemented",
        SERVICE_NOT_IMPLEMENTED => "service or option not implemented",
        USER_NOT_MEMBER_OF_CUG => "user not member of closed user group",
        INCOMPATIBLE_DESTINATION => "incompatible destination",
        RECOVERY_ON_TIMER_EXPIRY => "recovery on timer expiry",
        PROTOCOL_ERROR => "protocol error",
        INTERWORKING => "interworking",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn named_causes_have_their_q850_values() {
        for (cause, value) in [
            (UNALLOCATED_NUMBER, 1),
            (NO_ROUTE_TO_DESTINATION, 3),
            (NORMAL_CLEARING, 16),
            (USER_BUSY, 17),
            (NO_USER_RESPONDING, 18),
            (NO_ANSWER, 19),
            (CALL_REJECTED, 21),
            (NUMBER_CHANGED, 22),
            (DESTINATION_OUT_OF_ORDER, 27),
            (INVALID_NUMBER_FORMAT, 28),
            (NORMAL_UNSPECIFIED, 31),
            (NO_CIRCUIT_AVAILABLE, 34),
            (NETWORK_OUT_OF_ORDER, 38),
            (TEMPORARY_FAILURE, 41),
            (SWITCHING_EQUIPMENT_CONGESTION, 42),
            (RESOURCE_UNAVAILABLE, 47),
            (INCOMPATIBLE_DESTINATION, 88),
            (RECOVERY_ON_TIMER_EXPIRY, 102),
            (INTERWORKING, 127),
        ] {
            assert_eq!(cause, value);
            assert!(cause_name(cause).is_some(), "cause {cause} has no name");
        }
        assert_eq!(cause_name(16), Some("normal clearing"));
        assert_eq!(cause_name(0), None);
        assert_eq!(cause_name(200), None);
    }
}
