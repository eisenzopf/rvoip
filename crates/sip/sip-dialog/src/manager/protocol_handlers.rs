//! SIP Protocol Handlers Coordination for Dialog Management
//!
//! This module provides unified coordination of all SIP method handlers for the DialogManager.
//! It delegates to specialized protocol handler modules while maintaining a clean interface
//! for the core dialog management system.
//!
//! ## Architecture
//!
//! This module serves as a coordination layer that:
//! - Implements the main protocol handler traits by delegating to specialized modules
//! - Provides a unified interface for DialogManager to handle all SIP methods
//! - Maintains backwards compatibility with existing DialogManager API
//! - Reduces code duplication across protocol handlers

use std::net::SocketAddr;
use tracing::debug;

use super::core::DialogManager;
use super::session_coordination::SessionCoordinator;
use super::utils::SourceExtractor;
use crate::errors::{DialogError, DialogResult};
use crate::transaction::TransactionKey;
use rvoip_sip_core::types::header::{HeaderName, TypedHeader};
use rvoip_sip_core::types::refer_to::ReferTo;
use rvoip_sip_core::{Request, Response, StatusCode};

// Import all the specialized protocol handlers
use crate::protocol::{
    ByeHandler, InviteHandler, PrackHandler, RegisterHandler, ResponseHandler, UpdateHandler,
};

/// Trait for SIP method handling (main protocol coordination)
pub trait ProtocolHandlers {
    /// Handle INVITE requests (dialog-creating and re-INVITE)
    fn handle_invite_method(
        &self,
        request: Request,
        source: SocketAddr,
    ) -> impl std::future::Future<Output = DialogResult<()>> + Send;

    /// Handle BYE requests (dialog-terminating)
    fn handle_bye_method(
        &self,
        request: Request,
    ) -> impl std::future::Future<Output = DialogResult<()>> + Send;

    /// Handle CANCEL requests (transaction-cancelling)
    fn handle_cancel_method(
        &self,
        request: Request,
    ) -> impl std::future::Future<Output = DialogResult<()>> + Send;

    /// Handle ACK requests (transaction-completing)
    fn handle_ack_method(
        &self,
        request: Request,
    ) -> impl std::future::Future<Output = DialogResult<()>> + Send;

    /// Handle OPTIONS requests (capability discovery)
    fn handle_options_method(
        &self,
        request: Request,
        source: SocketAddr,
    ) -> impl std::future::Future<Output = DialogResult<()>> + Send;

    /// Handle UPDATE requests (session modification)
    fn handle_update_method(
        &self,
        request: Request,
    ) -> impl std::future::Future<Output = DialogResult<()>> + Send;

    /// Handle PRACK requests (RFC 3262 reliable-provisional acknowledgment)
    fn handle_prack_method(
        &self,
        request: Request,
    ) -> impl std::future::Future<Output = DialogResult<()>> + Send;

    /// Handle responses to client transactions
    fn handle_response_message(
        &self,
        response: Response,
        transaction_id: TransactionKey,
    ) -> impl std::future::Future<Output = DialogResult<()>> + Send;
}

/// Trait for additional method handling
pub trait MethodHandler {
    /// Handle REGISTER requests (non-dialog)
    fn handle_register_method(
        &self,
        request: Request,
        source: SocketAddr,
    ) -> impl std::future::Future<Output = DialogResult<()>> + Send;

    /// Handle INFO requests (mid-dialog)
    fn handle_info_method(
        &self,
        request: Request,
        source: SocketAddr,
    ) -> impl std::future::Future<Output = DialogResult<()>> + Send;

    /// Handle REFER requests (call transfer)
    fn handle_refer_method(
        &self,
        request: Request,
        source: SocketAddr,
    ) -> impl std::future::Future<Output = DialogResult<()>> + Send;

    /// Handle SUBSCRIBE requests (event subscription)
    fn handle_subscribe_method(
        &self,
        request: Request,
        source: SocketAddr,
    ) -> impl std::future::Future<Output = DialogResult<()>> + Send;

    /// Handle NOTIFY requests (event notification)
    fn handle_notify_method(
        &self,
        request: Request,
        source: SocketAddr,
    ) -> impl std::future::Future<Output = DialogResult<()>> + Send;
}

/// Implementation of ProtocolHandlers for DialogManager using specialized modules
impl ProtocolHandlers for DialogManager {
    /// Delegate INVITE handling to the specialized invite_handler module
    async fn handle_invite_method(&self, request: Request, source: SocketAddr) -> DialogResult<()> {
        InviteHandler::handle_invite_method(self, request, source).await
    }

    /// Delegate BYE handling to the specialized bye_handler module
    async fn handle_bye_method(&self, request: Request) -> DialogResult<()> {
        ByeHandler::handle_bye_method(self, request).await
    }

    /// UAS-side CANCEL handler (RFC 3261 §9.2).
    ///
    /// An inbound CANCEL targets a pending *server* INVITE transaction. We
    /// must:
    /// 1. Respond 200 OK on the CANCEL transaction itself.
    /// 2. Respond 487 Request Terminated on the pending INVITE server
    ///    transaction.
    /// 3. Terminate the associated dialog and emit a `CallCancelled`
    ///    session-coordination event.
    ///
    /// If there is no matching server INVITE (or the INVITE is ours, i.e.
    /// a client-side transaction — a peer can't cancel one of our outgoing
    /// calls), we respond 481 Call/Transaction Does Not Exist.
    async fn handle_cancel_method(&self, request: Request) -> DialogResult<()> {
        debug!("Processing CANCEL request");

        // Always create a server transaction for the CANCEL first so we
        // have a handle to respond on (either 200 OK or 481).
        let source = SourceExtractor::extract_from_request(&request);
        let cancel_tx = self
            .transaction_manager
            .create_server_transaction_deferred_events(request.clone(), source)
            .await
            .map_err(|_error| DialogError::TransactionError {
                message: "Failed to create server transaction for CANCEL".to_string(),
            })?;
        let cancel_tx_id = cancel_tx.id().clone();

        // Look up the matching INVITE server transaction.
        let invite_tx_id = self
            .transaction_manager
            .find_invite_server_transaction_for_cancel(&request)
            .await
            .map_err(|_error| DialogError::TransactionError {
                message: "Failed to find INVITE server transaction for CANCEL".to_string(),
            })?;

        self.handle_cancel_request_event(&cancel_tx_id, invite_tx_id.as_ref(), request)
            .await
    }

    /// Handle ACK requests (related to INVITE processing)
    async fn handle_ack_method(&self, request: Request) -> DialogResult<()> {
        debug!("Processing ACK request");

        // ACK can be for 2xx response (goes to dialog) or non-2xx response (goes to transaction)
        if let Some(dialog_id) = self.find_dialog_for_request(&request).await {
            // Dialog-level ACK (for 2xx responses) - delegate to invite handler
            self.process_ack_in_dialog(request, dialog_id).await
        } else {
            // Transaction-level ACK (for non-2xx responses)
            // These are handled automatically by transaction-core
            debug!("ACK for non-2xx response - handled by transaction layer");
            Ok(())
        }
    }

    /// Handle OPTIONS requests with unified configuration support
    async fn handle_options_method(
        &self,
        request: Request,
        source: SocketAddr,
    ) -> DialogResult<()> {
        debug!("Processing OPTIONS request from {}", source);

        // Create server transaction
        let server_transaction = self
            .transaction_manager
            .create_server_transaction(request.clone(), source)
            .await
            .map_err(|_error| DialogError::TransactionError {
                message: "Failed to create server transaction for OPTIONS".to_string(),
            })?;

        let transaction_id = server_transaction.id().clone();

        // Auto mode sends the canonical response directly. In application
        // observation mode the same response is still transaction-owned; the
        // request is reported only after that wire outcome commits.
        let readiness = self.options_readiness(&request, source);
        if self.should_auto_respond_to_options() {
            debug!("Auto-responding to OPTIONS request (configured for auto-response)");
            self.send_basic_options_response(&transaction_id, &request, readiness)
                .await?;
        } else {
            // Standalone OPTIONS is transaction-owned. Commit the canonical
            // capability response before publishing the application copy so
            // an absent, stalled, or failing observer cannot alter the wire
            // outcome or become a second response authority.
            self.send_basic_options_response(&transaction_id, &request, readiness)
                .await?;

            debug!("Publishing post-response OPTIONS observation");
            let event = crate::events::SessionCoordinationEvent::CapabilityQuery {
                transaction_id: transaction_id.clone(),
                request: request.clone(),
                source,
            };
            if let Err(_error) = self.try_emit_session_coordination_event(event).await {
                debug!("OPTIONS observation was not delivered");
            }
        }

        debug!("OPTIONS request processed");
        Ok(())
    }

    /// Delegate UPDATE handling to the specialized update_handler module
    async fn handle_update_method(&self, request: Request) -> DialogResult<()> {
        UpdateHandler::handle_update_method(self, request).await
    }

    /// Delegate PRACK handling to the specialized prack_handler module
    async fn handle_prack_method(&self, request: Request) -> DialogResult<()> {
        PrackHandler::handle_prack_method(self, request).await
    }

    /// Delegate response handling to the specialized response_handler module
    async fn handle_response_message(
        &self,
        response: Response,
        transaction_id: TransactionKey,
    ) -> DialogResult<()> {
        ResponseHandler::handle_response_message(self, response, transaction_id).await
    }
}

/// Implementation of MethodHandler for DialogManager
impl MethodHandler for DialogManager {
    /// Delegate REGISTER handling to the specialized register_handler module
    async fn handle_register_method(
        &self,
        request: Request,
        source: SocketAddr,
    ) -> DialogResult<()> {
        RegisterHandler::handle_register_method(self, request, source).await
    }

    /// Handle INFO requests (simple forwarding to session layer)
    async fn handle_info_method(&self, request: Request, source: SocketAddr) -> DialogResult<()> {
        debug!("Processing INFO request from {}", source);

        if let Some(dialog_id) = self.find_dialog_for_request(&request).await {
            // Forward to session layer for application-specific handling
            let server_transaction = self
                .transaction_manager
                .create_server_transaction(request.clone(), source)
                .await
                .map_err(|_error| DialogError::TransactionError {
                    message: "Failed to create server transaction for INFO".to_string(),
                })?;

            let transaction_id = server_transaction.id().clone();

            // Retain the exact UAS transaction with the dialog. The INFO
            // application surface carries this key back to session-core so a
            // response cannot be misrouted to the retained INVITE or another
            // concurrent in-dialog request.
            self.link_transaction_to_dialog_indexed(&transaction_id, &dialog_id);
            self.pending_response_transaction_by_dialog
                .insert(dialog_id.clone(), transaction_id.clone());

            let event = crate::events::SessionCoordinationEvent::ReInvite {
                dialog_id: dialog_id.clone(),
                transaction_id: transaction_id.clone(),
                request: request.clone(),
            };

            if self.notify_session_layer(event).await.is_err() {
                // The exact transaction was linked only after the request was
                // matched to this dialog. Revalidate that ownership before
                // authoring the fail-closed response; a stale or foreign key
                // must never receive a response for this request.
                let transaction_dialog = self.find_dialog_for_transaction(&transaction_id)?;
                if transaction_dialog != dialog_id {
                    return Err(DialogError::routing_error(
                        "INFO dispatch failure transaction ownership changed",
                    ));
                }
                let response = crate::transaction::utils::response_builders::create_response(
                    &request,
                    StatusCode::ServiceUnavailable,
                );
                self.send_unowned_final_response_classified(&transaction_id, response)
                    .await?;
                // No session owner accepted this request, so there will be no
                // later session-authored response or dialog callback to retire
                // these exact-correlation indexes. The transaction itself
                // retains its final response for RFC retransmission handling;
                // release only the dialog dispatch/pending-response indexes.
                self.retire_unowned_response_indexes(&dialog_id, &transaction_id);
                return Ok(());
            }
            debug!(
                "INFO request forwarded to session layer for dialog {}",
                dialog_id
            );
            Ok(())
        } else {
            // Send 481 Call/Transaction Does Not Exist
            let server_transaction = self
                .transaction_manager
                .create_server_transaction(request.clone(), source)
                .await
                .map_err(|_error| DialogError::TransactionError {
                    message: "Failed to create server transaction for INFO".to_string(),
                })?;

            let transaction_id = server_transaction.id().clone();
            let response = crate::transaction::utils::response_builders::create_response(
                &request,
                StatusCode::CallOrTransactionDoesNotExist,
            );

            self.send_unowned_final_response_classified(&transaction_id, response)
                .await?;

            debug!("INFO processed with 481 response (no dialog found)");
            Ok(())
        }
    }

    /// Handle REFER requests (call transfer)
    async fn handle_refer_method(&self, request: Request, source: SocketAddr) -> DialogResult<()> {
        debug!("Processing REFER request from {}", source);

        if let Some(dialog_id) = self.find_dialog_for_request(&request).await {
            // Create server transaction
            let server_transaction = self
                .transaction_manager
                .create_server_transaction(request.clone(), source)
                .await
                .map_err(|_error| DialogError::TransactionError {
                    message: "Failed to create server transaction for REFER".to_string(),
                })?;

            let transaction_id = server_transaction.id().clone();

            // Parse Refer-To header using sip-core's ReferTo type
            let refer_to = request
                .typed_header::<ReferTo>()
                .ok_or_else(|| DialogError::ProtocolError {
                    message: "Missing or invalid Refer-To header".to_string(),
                })?
                .clone();

            // Extract optional Referred-By header
            let referred_by = request
                .get_header_value(&rvoip_sip_core::HeaderName::ReferredBy)
                .map(|s| s.to_string());

            // Extract optional Replaces header (for attended transfer)
            // Note: Replaces is not a standard HeaderName in sip-core yet,
            // so we'll look for it as a raw header
            let replaces = request
                .all_headers()
                .iter()
                .find(|h| h.name().to_string().eq_ignore_ascii_case("replaces"))
                .map(|h| {
                    let header_str = h.to_string();
                    header_str.split(':').nth(1).map(|s| s.trim().to_string())
                })
                .flatten();

            // Forward to session layer FIRST - let session-core decide Accept/Reject
            // Session-core will send the appropriate response (202 Accepted or 4xx/5xx rejection)
            // via the transaction_id that we include in the event.
            // SIP_API_DESIGN_2 §7.5 — pull the original wire bytes the
            // transport cached so STIR/SHAKEN-style consumers see the
            // upstream form unchanged. Synthetic / mock-transport paths
            // fall back to re-serialising the parsed Request.
            let raw_request = self
                .transaction_manager
                .take_inbound_bytes(&transaction_id)
                .or_else(|| Some(bytes::Bytes::from(request.to_bytes())));
            let event = crate::events::SessionCoordinationEvent::TransferRequest {
                dialog_id: dialog_id.clone(),
                transaction_id: transaction_id.clone(),
                refer_to,
                referred_by,
                replaces,
                raw_request,
            };

            if self.notify_session_layer(event).await.is_err() {
                let response = crate::transaction::utils::response_builders::create_response(
                    &request,
                    StatusCode::ServiceUnavailable,
                );
                self.send_unowned_final_response_classified(&transaction_id, response)
                    .await?;
                self.retire_unowned_response_indexes(&dialog_id, &transaction_id);
                return Ok(());
            }
            debug!(
                "REFER request forwarded to session layer as TransferRequest for dialog {}",
                dialog_id
            );
            Ok(())
        } else {
            // REFER outside dialog - send 481
            let server_transaction = self
                .transaction_manager
                .create_server_transaction(request.clone(), source)
                .await
                .map_err(|_error| DialogError::TransactionError {
                    message: "Failed to create server transaction for REFER".to_string(),
                })?;

            let transaction_id = server_transaction.id().clone();
            let response = crate::transaction::utils::response_builders::create_response(
                &request,
                StatusCode::CallOrTransactionDoesNotExist,
            );

            self.send_unowned_final_response_classified(&transaction_id, response)
                .await?;

            debug!("REFER processed with 481 response (no dialog found)");
            Ok(())
        }
    }

    /// Handle SUBSCRIBE requests using SubscriptionManager
    async fn handle_subscribe_method(
        &self,
        request: Request,
        source: SocketAddr,
    ) -> DialogResult<()> {
        debug!("Processing SUBSCRIBE request from {}", source);

        // Use SubscriptionManager if available
        if let Some(ref subscription_manager) = self.subscription_manager {
            // Get local address - use configured or dialog manager's local address
            let local_addr = self.local_address;

            // Handle subscription with SubscriptionManager
            let (response, dialog_id) = subscription_manager
                .handle_subscribe(request.clone(), source, local_addr)
                .await?;

            // Create server transaction for the response
            let server_transaction = self
                .transaction_manager
                .create_server_transaction(request.clone(), source)
                .await
                .map_err(|_error| DialogError::TransactionError {
                    message: "Failed to create server transaction for SUBSCRIBE".to_string(),
                })?;

            let transaction_id = server_transaction.id().clone();

            // Send the response
            self.transaction_manager
                .send_response(&transaction_id, response)
                .await
                .map_err(|_error| DialogError::TransactionError {
                    message: "Failed to send SUBSCRIBE response".to_string(),
                })?;

            // If a dialog was created, store it
            if let Some(dialog_id) = dialog_id {
                debug!("SUBSCRIBE created subscription dialog {}", dialog_id);
                // Note: The actual dialog creation happens in SubscriptionManager
                // We might want to sync this with DialogManager's dialog store later
            }

            debug!("SUBSCRIBE request handled by SubscriptionManager");
            Ok(())
        } else {
            // RFC 6665 §8.3.2: without a subscription/event-package owner we
            // cannot create a subscription. Do not misroute SUBSCRIBE as a
            // generic capability query or leave response ownership ambiguous.
            let server_transaction = self
                .transaction_manager
                .create_server_transaction(request.clone(), source)
                .await
                .map_err(|_error| DialogError::TransactionError {
                    message: "Failed to create server transaction for SUBSCRIBE".to_string(),
                })?;

            let transaction_id = server_transaction.id().clone();
            let response = crate::transaction::utils::response_builders::create_response(
                &request,
                StatusCode::BadEvent,
            );
            self.transaction_manager
                .send_response(&transaction_id, response)
                .await
                .map_err(|_error| DialogError::TransactionError {
                    message: "Failed to send 489 response to SUBSCRIBE".to_string(),
                })?;
            debug!("SUBSCRIBE rejected with 489 because no subscription owner is installed");
            Ok(())
        }
    }

    /// Handle NOTIFY requests using SubscriptionManager
    async fn handle_notify_method(&self, request: Request, source: SocketAddr) -> DialogResult<()> {
        debug!("Processing NOTIFY request from {}", source);

        // Resolve the matching dialog up front — both the SubscriptionManager
        // path and the fallback need the id to route the downstream
        // cross-crate NotifyReceived event back to session-core.
        let dialog_id = self.find_dialog_for_request(&request).await;

        // Extract the fields session-core needs before we move `request` into
        // the server transaction. Values are raw strings so session-core
        // owns parsing (sipfrag / subscription-state / etc.).
        let notify_fields = extract_notify_fields(&request, &self.transaction_manager);

        // Use SubscriptionManager if available
        if let Some(ref subscription_manager) = self.subscription_manager {
            // Handle NOTIFY with SubscriptionManager
            let response = subscription_manager
                .handle_notify(request.clone(), source)
                .await?;

            // Create server transaction for the response
            let server_transaction = self
                .transaction_manager
                .create_server_transaction(request.clone(), source)
                .await
                .map_err(|_error| DialogError::TransactionError {
                    message: "Failed to create server transaction for NOTIFY".to_string(),
                })?;

            let transaction_id = server_transaction.id().clone();

            // When this dialog is attached to session-core, commit the typed
            // lifecycle input before acknowledging it on the wire. The event
            // hub is a direct causal handler here, not an observer bus.
            if let Some(dialog_id) = dialog_id.as_ref() {
                self.publish_notify_received(dialog_id, notify_fields)
                    .await?;
            }

            // Send the response (always 200 OK per RFC 6665)
            self.transaction_manager
                .send_response(&transaction_id, response)
                .await
                .map_err(|_error| DialogError::TransactionError {
                    message: "Failed to send NOTIFY response".to_string(),
                })?;

            debug!("NOTIFY request handled by SubscriptionManager");

            Ok(())
        } else if let Some(dialog_id) = dialog_id {
            // Mapped NOTIFY in an existing dialog without SubscriptionManager.
            let server_transaction = self
                .transaction_manager
                .create_server_transaction(request.clone(), source)
                .await
                .map_err(|_error| DialogError::TransactionError {
                    message: "Failed to create server transaction for NOTIFY".to_string(),
                })?;

            let transaction_id = server_transaction.id().clone();

            self.publish_notify_received(&dialog_id, notify_fields)
                .await?;

            // Reply 200 OK per RFC 6665 §4.1.3 — the session layer doesn't
            // need to approve acceptance of a NOTIFY in an established
            // subscription; it only wants the payload for its own tracking.
            let response = crate::transaction::utils::response_builders::create_response(
                &request,
                StatusCode::Ok,
            );
            self.transaction_manager
                .send_response(&transaction_id, response)
                .await
                .map_err(|_error| DialogError::TransactionError {
                    message: "Failed to send 200 OK to NOTIFY".to_string(),
                })?;

            debug!("Mapped NOTIFY accepted for dialog {}", dialog_id);
            Ok(())
        } else {
            // NOTIFY outside dialog - could be unsolicited, send 481
            let server_transaction = self
                .transaction_manager
                .create_server_transaction(request.clone(), source)
                .await
                .map_err(|_error| DialogError::TransactionError {
                    message: "Failed to create server transaction for NOTIFY".to_string(),
                })?;

            let transaction_id = server_transaction.id().clone();
            let response = crate::transaction::utils::response_builders::create_response(
                &request,
                StatusCode::CallOrTransactionDoesNotExist,
            );

            self.transaction_manager
                .send_response(&transaction_id, response)
                .await
                .map_err(|_error| DialogError::TransactionError {
                    message: "Failed to send 481 response to NOTIFY".to_string(),
                })?;

            debug!("NOTIFY processed with 481 response (no dialog found)");
            Ok(())
        }
    }
}

/// Raw NOTIFY fields extracted from the wire, ready to ship on
/// `DialogToSessionEvent::NotifyReceived`. Kept as raw strings so the
/// session layer owns any further parsing (`message/sipfrag` for REFER
/// progress reporting, typed Subscription-State, etc.).
struct NotifyFields {
    event_package: String,
    subscription_state: Option<String>,
    content_type: Option<String>,
    body: Option<String>,
    /// SIP_API_DESIGN_2 §7.5 — original inbound NOTIFY bytes preserved
    /// so session-core can build an `IncomingRequest` view with
    /// header-level access.
    raw_request: Option<bytes::Bytes>,
    /// Transport metadata for the inbound NOTIFY hop.
    transport: Option<rvoip_infra_common::events::cross_crate::SipTransportContext>,
}

fn extract_notify_fields(
    request: &Request,
    transaction_manager: &crate::transaction::TransactionManager,
) -> NotifyFields {
    let event_package = request
        .header(&HeaderName::Event)
        .and_then(|h| match h {
            TypedHeader::Event(e) => Some(e.event_type.to_string()),
            _ => None,
        })
        .unwrap_or_default();

    let subscription_state = request
        .header(&HeaderName::SubscriptionState)
        .and_then(|h| match h {
            TypedHeader::SubscriptionState(s) => Some(s.to_string()),
            _ => None,
        });

    let content_type = request
        .header(&HeaderName::ContentType)
        .and_then(|h| match h {
            TypedHeader::ContentType(ct) => Some(ct.to_string()),
            _ => None,
        });

    let body_bytes = request.body();
    let body = if body_bytes.is_empty() {
        None
    } else {
        Some(String::from_utf8_lossy(body_bytes).into_owned())
    };

    // SIP_API_DESIGN_2 §7.5: prefer the transport-cached wire bytes so
    // STIR/SHAKEN consumers verify against the upstream form. Mock /
    // synthetic paths fall back to re-serialising the parsed Request.
    let transaction_key = crate::transaction::utils::transaction_key_from_request(request);
    let raw_request = transaction_key
        .as_ref()
        .and_then(|key| transaction_manager.peek_inbound_bytes(key))
        .or_else(|| Some(bytes::Bytes::from(request.to_bytes())));
    let transport = transaction_key
        .as_ref()
        .and_then(|key| transaction_manager.peek_inbound_transport(key));

    NotifyFields {
        event_package,
        subscription_state,
        content_type,
        body,
        raw_request,
        transport,
    }
}

impl DialogManager {
    async fn publish_notify_received(
        &self,
        dialog_id: &crate::dialog::dialog_id::DialogId,
        fields: NotifyFields,
    ) -> DialogResult<()> {
        let Some(session_id) = self.get_session_id(dialog_id) else {
            // A standalone sip-dialog SubscriptionManager is itself the owner;
            // no rvoip-sip lifecycle is attached in this case.
            return Ok(());
        };
        let hub = self
            .event_hub
            .read()
            .await
            .as_ref()
            .cloned()
            .ok_or_else(|| {
                DialogError::routing_error("mapped NOTIFY has no authoritative session route")
            })?;

        let event = rvoip_infra_common::events::cross_crate::RvoipCrossCrateEvent::DialogToSession(
            rvoip_infra_common::events::cross_crate::DialogToSessionEvent::NotifyReceived {
                session_id,
                event_package: fields.event_package,
                subscription_state: fields.subscription_state,
                content_type: fields.content_type,
                body: fields.body,
                raw_request: fields.raw_request,
                transport: fields.transport,
            },
        );

        match hub.try_publish_cross_crate_event(event).await {
            Ok(true) => Ok(()),
            Ok(false) => Err(DialogError::routing_error(
                "mapped NOTIFY had no authoritative session handler",
            )),
            Err(_error) => Err(DialogError::routing_error(
                "authoritative NotifyReceived handler failed",
            )),
        }
    }
}

#[cfg(test)]
mod exact_method_response_tests {
    #[test]
    fn info_and_refer_fallbacks_use_classified_exact_transactions() {
        let source = include_str!("protocol_handlers.rs");
        let info = source
            .split("async fn handle_info_method(&self, request: Request, source: SocketAddr)")
            .nth(1)
            .and_then(|tail| tail.split("/// Handle REFER requests").next())
            .expect("INFO handler source");
        let refer = source
            .split("async fn handle_refer_method(&self, request: Request, source: SocketAddr)")
            .nth(1)
            .and_then(|tail| tail.split("/// Handle SUBSCRIBE requests").next())
            .expect("REFER handler source");

        for (name, handler) in [("INFO", info), ("REFER", refer)] {
            assert!(handler.contains("StatusCode::ServiceUnavailable"), "{name}");
            assert!(
                handler.contains("StatusCode::CallOrTransactionDoesNotExist"),
                "{name}"
            );
            assert!(
                handler
                    .matches("send_unowned_final_response_classified")
                    .count()
                    >= 2,
                "{name}"
            );
            assert!(!handler.contains("transaction_manager\n                .send_response"));
        }
    }
}

#[cfg(test)]
mod cancel_single_writer_tests {
    #[test]
    fn direct_cancel_facade_defers_publication_and_has_no_response_writer() {
        let facade_source = include_str!("protocol_handlers.rs");
        let facade = facade_source
            .split("async fn handle_cancel_method(&self, request: Request) -> DialogResult<()> {")
            .nth(1)
            .and_then(|tail| tail.split("/// Handle ACK requests").next())
            .expect("direct CANCEL facade source");

        assert!(facade.contains("create_server_transaction_deferred_events("));
        assert!(facade.contains("handle_cancel_request_event("));
        assert!(!facade.contains("create_response("));
        assert!(!facade.contains(".send_response("));
        assert!(!facade.contains("terminate_dialog_for_tx_and_emit_cancelled("));

        let core_source = include_str!("core.rs");
        let owner = core_source
            .split("pub(crate) async fn handle_cancel_request_event(")
            .nth(1)
            .and_then(|tail| tail.split("/// Get the configured local address").next())
            .expect("authoritative CANCEL mechanics source");
        assert!(owner.contains("StatusCode::CallOrTransactionDoesNotExist"));
        assert!(owner.contains("StatusCode::Ok"));
        assert!(owner.contains("StatusCode::RequestTerminated"));
        assert!(owner.contains("terminate_dialog_for_tx_and_emit_cancelled_authoritative("));
    }
}

#[cfg(test)]
mod notify_causal_authority_tests {
    #[test]
    fn subscribe_without_a_protocol_owner_returns_bad_event() {
        let source = include_str!("protocol_handlers.rs");
        let handler = source
            .split("async fn handle_subscribe_method(")
            .nth(1)
            .and_then(|tail| tail.split("async fn handle_notify_method(").next())
            .expect("SUBSCRIBE handler source");
        assert!(handler.contains("StatusCode::BadEvent"));
        assert!(!handler.contains("SessionCoordinationEvent::CapabilityQuery"));
        assert!(!handler.contains("forwarded to session layer"));
    }

    #[test]
    fn mapped_notify_commits_before_its_single_wire_ack() {
        let source = include_str!("protocol_handlers.rs");
        let handler = source
            .split("async fn handle_notify_method(")
            .nth(1)
            .and_then(|tail| tail.split("/// Raw NOTIFY fields").next())
            .expect("NOTIFY handler source");
        let publish = ["publish_", "notify_received"].concat();
        let send = [".send_", "response(&transaction_id, response)"].concat();
        let publishes = handler
            .match_indices(&publish)
            .map(|(index, _)| index)
            .collect::<Vec<_>>();
        let sends = handler
            .match_indices(&send)
            .map(|(index, _)| index)
            .collect::<Vec<_>>();

        assert_eq!(publishes.len(), 2, "both mapped NOTIFY paths must commit");
        assert_eq!(sends.len(), 3, "two 200 paths plus the unmapped 481 path");
        assert!(publishes[0] < sends[0]);
        assert!(publishes[1] < sends[1]);

        let delivery = source
            .split("async fn publish_notify_received(")
            .nth(1)
            .and_then(|tail| tail.split("/// Helper methods").next())
            .expect("NOTIFY delivery source");
        assert!(delivery.contains("DialogResult<()>"));
        assert!(delivery.contains("try_publish_cross_crate_event(event)"));
        assert!(!delivery.contains("Failed to publish NotifyReceived"));
    }
}

/// Helper methods for protocol coordination
impl DialogManager {
    /// Send the OPTIONS response with supported methods: `200`, or `503`
    /// (with `Retry-After` when set) when the OPTIONS policy reports the
    /// endpoint unavailable.
    async fn send_basic_options_response(
        &self,
        transaction_id: &TransactionKey,
        request: &Request,
        readiness: crate::api::OptionsReadiness,
    ) -> DialogResult<()> {
        // The capabilities a UAS lists in a 200 to OPTIONS (RFC 3261 §11.2):
        // the same ones its requests are checked against.
        let capabilities = self.uas_capabilities();
        let status = match readiness {
            crate::api::OptionsReadiness::Ready => rvoip_sip_core::StatusCode::Ok,
            crate::api::OptionsReadiness::Unavailable { .. } => {
                rvoip_sip_core::StatusCode::ServiceUnavailable
            }
        };
        let mut response =
            crate::transaction::utils::response_builders::create_response(request, status);
        response.headers.push(capabilities.allow_header());
        response.headers.push(capabilities.accept_header());
        response.headers.push(capabilities.supported_header());
        if let Some(seconds) = readiness.retry_after_secs() {
            response
                .headers
                .push(rvoip_sip_core::TypedHeader::RetryAfter(
                    rvoip_sip_core::types::retry_after::RetryAfter::new(seconds),
                ));
        }

        self.transaction_manager
            .send_response(transaction_id, response)
            .await
            .map_err(|_error| DialogError::TransactionError {
                message: "Failed to send OPTIONS response".to_string(),
            })?;

        debug!("Sent basic OPTIONS response");
        Ok(())
    }
}
