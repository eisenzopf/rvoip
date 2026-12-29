//! The place where a dialog owner decides which addresses may speak in a dialog.

use super::TransactionKey;
use rvoip_sip_core::Request;
use rvoip_sip_transport::TransportRoute;
use std::net::SocketAddr;

/// Asked before the transaction layer acts on a request, so a refused one
/// changes nothing. Answers need no such question: the transaction layer takes
/// one only from the address that its request went to. The answers come from
/// memory and never wait.
pub(crate) trait DialogPeerGate: Send + Sync {
    /// Whether this request may come from `source`.
    fn admits_request(&self, request: &Request, source: SocketAddr) -> bool;

    /// Where a request goes that ends the handshake of one answered INVITE:
    /// its ACK, or the BYE for a branch that isn't kept. `invite_route` is
    /// where the INVITE went, `wanted` where the answer points.
    fn answer_route(
        &self,
        invite: &TransactionKey,
        request: &Request,
        invite_route: TransportRoute,
        wanted: TransportRoute,
    ) -> TransportRoute;
}
