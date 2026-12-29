//! Keeps every request of a dialog at the addresses that its policy allows.

use super::{
    core::DialogManager, transaction_integration::InviteFailoverAttemptIndex, utils::DialogUtils,
};
use crate::{
    config::DialogManagerConfig,
    dialog::{
        dialog_impl::{contact_uri, route_set_from_request, route_set_from_response_for_uac},
        media_peers::{refused_media, MediaRefusal},
        peer_policy::{
            check_uri, is_own_listener, select, DialogPeer, DialogPeerPolicy, PeerRefusal,
        },
        Dialog, DialogId,
    },
    errors::{DialogError, DialogResult},
    transaction::{
        peer_gate::DialogPeerGate, transport::multiplexed::exact_next_hop_uri_for_request,
        TransactionKey,
    },
};
use dashmap::DashMap;
use rvoip_sip_core::{
    types::{headers::HeaderName, uri::Uri},
    Method, Request, Response, StatusCode, TypedHeader,
};
use rvoip_sip_transport::{resolver::ResolvedTarget, TransportRoute};
use std::{
    net::SocketAddr,
    sync::{Arc, RwLock},
};
use tracing::warn;

/// The peer names an address that the dialog may not use. Nothing was sent.
const PEER_REFUSED: &str = "The peer names an address outside the dialog's policy";
/// The same for a media address in the peer's SDP.
const MEDIA_REFUSED: &str = "The peer names a media address outside the dialog's policy";

pub(crate) fn is_peer_refused(error: &DialogError) -> bool {
    matches!(error, DialogError::RoutingError { message } if message == PEER_REFUSED)
}

type SharedConfig = Arc<RwLock<Option<DialogManagerConfig>>>;

fn listener_policy(config: &SharedConfig) -> Option<DialogPeerPolicy> {
    let config = config.read().ok()?;
    config.as_ref()?.dialog_config().peers.clone()
}

fn listeners(config: &SharedConfig, bound: SocketAddr) -> Vec<SocketAddr> {
    let mut own = vec![bound];
    if let Ok(config) = config.read() {
        if let Some(config) = config.as_ref() {
            own.extend(config.advertised_local_address());
            own.extend(config.tls_local_address());
            own.extend(config.tls_advertised_local_address());
        }
    }
    own
}

/// The dialog maps that the transaction layer's gate reads.
struct PeerGate {
    config: SharedConfig,
    bound: SocketAddr,
    dialogs: Arc<DashMap<DialogId, Dialog>>,
    dialog_lookup: Arc<DashMap<String, DialogId>>,
    early_dialog_lookup: Arc<DashMap<String, DialogId>>,
    transaction_to_dialog: Arc<DashMap<TransactionKey, DialogId>>,
    /// Keeps the dialog of a dial for as long as another branch may answer.
    dials: Arc<DashMap<Arc<TransactionKey>, InviteFailoverAttemptIndex>>,
}

impl PeerGate {
    fn dialog_of_request(&self, request: &Request) -> Option<DialogId> {
        let (call_id, from_tag, to_tag) = DialogUtils::extract_dialog_info(request)?;
        let from_tag = from_tag?;
        if let Some(to_tag) = to_tag {
            let (ours, theirs) =
                DialogUtils::create_bidirectional_keys(&call_id, &from_tag, &to_tag);
            if let Some(id) = [ours, theirs]
                .iter()
                .find_map(|key| self.dialog_lookup.get(key).map(|id| id.clone()))
            {
                return Some(id);
            }
        }
        let key = DialogUtils::create_early_lookup_key(&call_id, &from_tag);
        self.early_dialog_lookup.get(&key).map(|id| id.clone())
    }

    fn dialog_of_transaction(&self, transaction: &TransactionKey) -> Option<DialogId> {
        self.transaction_to_dialog
            .get(transaction)
            .map(|id| id.clone())
            .or_else(|| {
                self.dials
                    .get(transaction)
                    .map(|dial| dial.dialog_id.clone())
            })
    }

    fn peer_of_transaction(&self, transaction: &TransactionKey) -> Option<DialogPeer> {
        self.dialog_of_transaction(transaction)
            .and_then(|id| {
                self.dialogs
                    .get(&id)
                    .and_then(|dialog| dialog.peer.as_deref().cloned())
            })
            .or_else(|| listener_policy(&self.config).map(DialogPeer::new))
    }
}

impl DialogPeerGate for PeerGate {
    fn admits_request(&self, request: &Request, source: SocketAddr) -> bool {
        let peer = self
            .dialog_of_request(request)
            .and_then(|id| self.dialogs.get(&id).map(|dialog| dialog.peer.clone()));
        let admitted = match peer {
            Some(Some(peer)) => peer.policy.allows(peer.answered, source.ip()),
            Some(None) => true,
            // The first INVITE of a call. Its source is the address that
            // later requests are held to.
            None if request.method() == Method::Invite => {
                listener_policy(&self.config).is_none_or(|policy| policy.admits_caller(source.ip()))
            }
            None => true,
        };
        if !admitted {
            warn!(source = %source.ip(), "Refused a SIP request from an address outside its call");
        }
        admitted
    }

    fn answer_route(
        &self,
        invite: &TransactionKey,
        request: &Request,
        invite_route: TransportRoute,
        wanted: TransportRoute,
    ) -> TransportRoute {
        let Some(peer) = self.peer_of_transaction(invite) else {
            return wanted;
        };
        let own = listeners(&self.config, self.bound);
        let answered = Some(invite_route.destination.ip());
        let allowed = |address: SocketAddr| {
            peer.policy.allows(answered, address.ip()) && !is_own_listener(&own, address)
        };
        let next_hop = exact_next_hop_uri_for_request(request).ok();
        if let (Some(uri), Some((checked, target))) = (&next_hop, &peer.next_hop) {
            if uri == checked {
                return route_to(target, &invite_route);
            }
        }
        // A name that wasn't looked up and checked leads nowhere.
        let is_address = next_hop.as_ref().is_some_and(|uri| {
            check_uri(uri, false).is_ok()
                && crate::transaction::manager::utils::socket_addr_from_uri(uri).is_some()
        });
        if is_address && allowed(wanted.destination) {
            return wanted;
        }
        // The transaction layer takes an answer only from where its INVITE
        // went, so that is also where the answer came from.
        invite_route
    }
}

/// The route to a checked target. It keeps the connection of the INVITE when
/// both lead to the same place.
fn route_to(target: &ResolvedTarget, invite_route: &TransportRoute) -> TransportRoute {
    if target.addr == invite_route.destination {
        return invite_route.clone();
    }
    let mut route = TransportRoute::new(target.addr).with_transport_type(target.transport);
    route.authority = target.authority.clone();
    route.flow_id = target.flow_id;
    route
}

/// The next hop that a message from the peer names: the first entry of the
/// route set if it brings one, otherwise its Contact.
fn named_next_hop(routes: &[Uri], contact: Option<&Uri>) -> Option<Uri> {
    routes.first().or(contact).cloned()
}

fn refused(refusal: PeerRefusal) -> DialogError {
    if let PeerRefusal::Address(Some(address)) = refusal {
        warn!(%address, "The peer of a SIP call names an address outside its networks");
    } else {
        warn!("The peer of a SIP call names an address that can't be used");
    }
    DialogError::routing_error(PEER_REFUSED)
}

fn check_media_addresses(
    policy: &DialogPeerPolicy,
    answered: Option<std::net::IpAddr>,
    headers: &[TypedHeader],
    body: &bytes::Bytes,
) -> DialogResult<()> {
    // Only this part of a body reaches the media negotiation.
    let Some(sdp) = rvoip_sip_core::body::session_description(headers, body) else {
        return Ok(());
    };
    match refused_media(policy, answered, &sdp) {
        Some(MediaRefusal::Address(address)) => {
            warn!(%address, "The peer of a SIP call names a media address that it may not use");
            Err(DialogError::routing_error(MEDIA_REFUSED))
        }
        Some(MediaRefusal::Unreadable) => {
            warn!("The peer of a SIP call sent an SDP that can't be read");
            Err(DialogError::routing_error(MEDIA_REFUSED))
        }
        None => Ok(()),
    }
}

/// How a request of the peer is declined that names a refused address.
pub(crate) fn refusal_status(error: &DialogError) -> Option<StatusCode> {
    match error {
        DialogError::RoutingError { message } if message == PEER_REFUSED => {
            Some(StatusCode::Forbidden)
        }
        DialogError::RoutingError { message } if message == MEDIA_REFUSED => {
            Some(StatusCode::NotAcceptableHere)
        }
        _ => None,
    }
}

impl DialogManager {
    /// Install the address gate if the configuration limits addresses.
    ///
    /// Without a policy no gate is installed. [`Self::limits_peers`] is then
    /// false, and requests, answers and dialogs skip all of this module.
    pub(crate) fn install_peer_gate_if_configured(&self) {
        if self.listener_peer_policy().is_none() {
            return;
        }
        self.transaction_manager
            .install_peer_gate(Arc::new(PeerGate {
                config: self.config.clone(),
                bound: self.local_address,
                dialogs: self.dialogs.clone(),
                dialog_lookup: self.dialog_lookup.clone(),
                early_dialog_lookup: self.early_dialog_lookup.clone(),
                transaction_to_dialog: self.transaction_to_dialog.clone(),
                dials: self.invite_failover_attempts.clone(),
            }));
    }

    /// Whether an address policy was configured. Every caller asks this first:
    /// it is one atomic load, where the checks look up and copy dialogs.
    #[inline]
    pub(crate) fn limits_peers(&self) -> bool {
        self.transaction_manager.peer_gate().is_some()
    }

    /// What holds the requests of this dialog, and whether they need a
    /// protected transport. A request can outlive its dialog; the policy of
    /// the listener still holds for it then.
    fn peer_of_dialog(&self, dialog_id: &DialogId) -> Option<(DialogPeer, bool)> {
        match self.get_dialog(dialog_id) {
            Ok(dialog) => dialog
                .peer
                .as_deref()
                .cloned()
                .map(|peer| (peer, dialog.secure_transport_required)),
            Err(_) => self
                .listener_peer_policy()
                .map(|policy| (DialogPeer::new(policy), false)),
        }
    }

    pub(crate) fn listener_peer_policy(&self) -> Option<DialogPeerPolicy> {
        listener_policy(&self.config)
    }

    /// Check the next hop that a message from the peer names and, if it may be
    /// used, keep its address for the dialog. Without a policy nothing changes.
    pub(crate) async fn accept_peer_target(
        &self,
        dialog_id: &DialogId,
        answered: Option<SocketAddr>,
        routes: &[Uri],
        contact: Option<&Uri>,
    ) -> DialogResult<()> {
        let (policy, known, secure) = {
            let dialog = self.get_dialog(dialog_id)?;
            let Some(peer) = &dialog.peer else {
                return Ok(());
            };
            (
                peer.policy.clone(),
                peer.answered,
                dialog.secure_transport_required,
            )
        };
        let answered = answered.map(|address| address.ip()).or(known);
        let checked = match named_next_hop(routes, contact) {
            Some(uri) => {
                let target = self
                    .check_next_hop(&policy, answered, secure, &uri)
                    .await
                    .map_err(refused)?;
                Some((uri, target))
            }
            None => None,
        };
        let mut dialog = self.get_dialog_mut(dialog_id)?;
        if let Some(peer) = dialog.peer.as_mut() {
            peer.answered = answered;
            if checked.is_some() {
                peer.next_hop = checked;
            }
        }
        Ok(())
    }

    /// Check the next hop and the SDP of a new call, before anybody rings.
    pub(crate) async fn check_new_call(
        &self,
        policy: &DialogPeerPolicy,
        request: &Request,
        source: SocketAddr,
    ) -> DialogResult<Option<(Uri, ResolvedTarget)>> {
        check_media_addresses(policy, Some(source.ip()), &request.headers, &request.body)?;
        let routes = route_set_from_request(request);
        let contact = contact_uri(request.header(&HeaderName::Contact));
        let Some(uri) = named_next_hop(&routes, contact.as_ref()) else {
            return Ok(None);
        };
        // An unspecified Contact means "answer where this came from".
        let observed = routes.is_empty()
            && crate::transaction::manager::utils::socket_addr_from_uri(&uri)
                .is_some_and(|address| address.ip().is_unspecified());
        if observed {
            return Ok(None);
        }
        let secure = matches!(uri.scheme, rvoip_sip_core::types::uri::Scheme::Sips)
            || matches!(request.uri.scheme, rvoip_sip_core::types::uri::Scheme::Sips);
        if let Some(contact) = &contact {
            // Behind a route, too, the Contact becomes our Request-URI.
            check_uri(contact, secure).map_err(refused)?;
        }
        self.check_next_hop(policy, Some(source.ip()), secure, &uri)
            .await
            .map(|target| Some((uri, target)))
            .map_err(refused)
    }

    /// Check the Contact and the SDP of a re-INVITE or UPDATE before anybody sees it. With
    /// a route set the next hop stays the same, whatever the Contact says.
    pub(crate) async fn check_offered_target(
        &self,
        dialog_id: &DialogId,
        request: &Request,
    ) -> DialogResult<()> {
        self.check_media(dialog_id, None, &request.headers, &request.body)?;
        let (peer, secure, routed) = {
            let dialog = self.get_dialog(dialog_id)?;
            let Some(peer) = &dialog.peer else {
                return Ok(());
            };
            (
                peer.clone(),
                dialog.secure_transport_required,
                !dialog.route_set.is_empty(),
            )
        };
        let Some(uri) = contact_uri(request.header(&HeaderName::Contact)) else {
            return Ok(());
        };
        if routed {
            return check_uri(&uri, secure).map_err(refused);
        }
        self.check_next_hop(&peer.policy, peer.answered, secure, &uri)
            .await
            .map(|_| ())
            .map_err(refused)
    }

    /// Check the media addresses in an SDP of the peer. `source` is where the
    /// message came from, or where the request went that it answers.
    pub(crate) fn check_media(
        &self,
        dialog_id: &DialogId,
        source: Option<SocketAddr>,
        headers: &[TypedHeader],
        body: &bytes::Bytes,
    ) -> DialogResult<()> {
        let Some((peer, _)) = self.peer_of_dialog(dialog_id) else {
            return Ok(());
        };
        let answered = source.map(|address| address.ip()).or(peer.answered);
        check_media_addresses(&peer.policy, answered, headers, body)
    }

    /// Check where a 2xx, or a reliable provisional answer, sends our later
    /// requests. `sent_to` is where the request went that it answers.
    pub(crate) async fn accept_answer_target(
        &self,
        dialog_id: &DialogId,
        sent_to: Option<SocketAddr>,
        response: &Response,
        forms_dialog: bool,
    ) -> DialogResult<()> {
        let mut routes = self.get_dialog(dialog_id)?.route_set.clone();
        if forms_dialog {
            let learned = route_set_from_response_for_uac(response);
            if !learned.is_empty() {
                routes = learned;
            }
        }
        let contact = contact_uri(response.header(&HeaderName::Contact));
        if let Some(contact) = &contact {
            // Behind a route, too, the Contact becomes our Request-URI.
            let secure = self.get_dialog(dialog_id)?.secure_transport_required;
            if self.get_dialog(dialog_id)?.peer.is_some() {
                check_uri(contact, secure).map_err(refused)?;
            }
        }
        let sent_to = sent_to.filter(|_| forms_dialog);
        self.accept_peer_target(dialog_id, sent_to, &routes, contact.as_ref())
            .await
    }

    async fn check_next_hop(
        &self,
        policy: &DialogPeerPolicy,
        answered: Option<std::net::IpAddr>,
        secure: bool,
        uri: &Uri,
    ) -> Result<ResolvedTarget, PeerRefusal> {
        check_uri(uri, secure)?;
        let candidates = self.resolve_uri_to_candidates(uri).await;
        let own = listeners(&self.config, self.local_address);
        select(policy, answered, &own, secure, candidates)
    }

    /// Hold a request inside a dialog to the checked address. This is the last
    /// step before the request gets its transaction, for every method.
    pub(crate) async fn hold_to_peer(
        &self,
        dialog_id: &DialogId,
        request: &Request,
        candidates: Vec<ResolvedTarget>,
    ) -> DialogResult<Vec<ResolvedTarget>> {
        let Some((peer, secure)) = self.peer_of_dialog(dialog_id) else {
            return Ok(candidates);
        };
        let next_hop = exact_next_hop_uri_for_request(request).map_err(|_| {
            DialogError::routing_error("Outbound request contains an unusable Route header")
        })?;
        if let Some((_, target)) = peer.next_hop.as_ref().filter(|(uri, _)| *uri == next_hop) {
            return Ok(vec![target.clone()]);
        }
        check_uri(&next_hop, secure).map_err(refused)?;
        let own = listeners(&self.config, self.local_address);
        let target =
            select(&peer.policy, peer.answered, &own, secure, candidates).map_err(refused)?;
        if let Ok(mut dialog) = self.get_dialog_mut(dialog_id) {
            if let Some(peer) = dialog.peer.as_mut() {
                peer.next_hop = Some((next_hop, target.clone()));
            }
        }
        Ok(vec![target])
    }
}
