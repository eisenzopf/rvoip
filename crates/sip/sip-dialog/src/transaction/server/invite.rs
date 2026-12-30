/// # INVITE Server Transaction Implementation
///
/// This module implements the INVITE server transaction state machine as defined in
/// [RFC 3261 Section 17.2.1](https://datatracker.ietf.org/doc/html/rfc3261#section-17.2.1).
///
/// ## State Machine
///
/// The INVITE server transaction follows this state machine:
///
/// ```text
///                                  |INVITE
///                                  |pass to TU
///                      INVITE      V send 100 if TU won't in 200ms
///                      send 100    +-----------+
///                         +--------|           |--------+101-199 from TU
///                         |        | Proceeding|        |send
///                         +------->|           |<-------+
///                                  +-----------+
///                                      |    |
///                                      |    | 2xx from TU
///                                      |    | send
///                                      |    V
///                                      |  +------+
///                                      |  |      |
///                                      |  |Terminated
///                                      |  |      |
///                                      |  +------+
///                                      |
///                                      |    | 3xx-6xx from TU
///                                      |    | send, create timer G
///                                      |    V
///                                  +-----------+
///                                  |           |----+
///                                  | Completed |    |Timer G fires
///                                  |           |    |send response, reset G
///                                  +-----------+    +--+
///                                     |  ^             |
///                                     |  +-------------+
///                                     | ACK
///                                     | -
///                                     |
///                                     V
///                                  +-----------+
///                                  |           |
///                                  | Confirmed |
///                                  |           |
///                                  +-----------+
///                                     |
///                                     | Timer I fires
///                                     |
///                                     V
///                                  +-----------+
///                                  |           |
///                                  | Terminated|
///                                  |           |
///                                  +-----------+
/// ```
///
/// ## Timers
///
/// INVITE server transactions use the following timers:
///
/// - **Timer G**: Initial value T1, doubles on each retransmission (up to T2). Controls response retransmissions in Completed state.
/// - **Timer H**: Typically 64*T1. Controls timeout waiting for ACK. When it fires, the transaction terminates with an error.
/// - **Timer I**: Typically 5s (UDP) or 0s (TCP/SCTP). Controls how long to wait in Confirmed state.
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, Mutex};
use tracing::{debug, error, trace, warn};

use rvoip_sip_core::prelude::*;
use rvoip_sip_transport::{Transport, TransportRoute};

use crate::transaction::common_logic;
use crate::transaction::error::{Error, Result};
use crate::transaction::logic::TransactionLogic;
use crate::transaction::runner::run_transaction_loop;
use crate::transaction::server::{
    CommonServerTransaction, ServerTransaction, ServerTransactionData,
};
use crate::transaction::timer::manager::ManagedTimerHandle;
use crate::transaction::timer::{TimerFactory, TimerManager, TimerSettings, TimerType};
use crate::transaction::timer_utils;
use crate::transaction::utils;
use crate::transaction::{
    AtomicTransactionState, InternalTransactionCommand, Transaction, TransactionAsync,
    TransactionEvent, TransactionKey, TransactionKind, TransactionState,
    DEFAULT_TRANSACTION_COMMAND_CHANNEL_CAPACITY,
};

/// Server INVITE transaction implementation as defined in RFC 3261 Section 17.2.1.
///
/// This struct implements the state machine for server INVITE transactions, which are used
/// for handling session establishment requests. INVITE server transactions have unique behavior, including:
///
/// - A four-state machine (Proceeding, Completed, Confirmed, Terminated)
/// - Special handling for ACK requests in the Completed state
/// - Response retransmission in the Completed state
/// - Unique timer requirements (Timers G, H, I, and RFC 6026 Timer L)
///
/// Key behaviors:
/// - In Proceeding state: Sends provisional (1xx) responses
/// - In Completed state: Retransmits final non-2xx response until ACK is received
/// - In Confirmed state: Waits for Timer I before terminating
/// - In Terminated state: Transaction is finished
#[derive(Debug, Clone)]
pub struct ServerInviteTransaction {
    data: Arc<ServerTransactionData>,
    dialog_setup_lock: Arc<Mutex<()>>,
}

/// Holds cancellation handles and dynamic state for Server INVITE timers.
///
/// Used by the transaction runner to manage the various timers required by the
/// INVITE server transaction state machine as defined in RFC 3261.
#[derive(Default, Debug)]
struct ServerInviteTimerHandles {
    /// Handle for Timer 100, which controls automatic 100 Trying response
    timer_100: Option<ManagedTimerHandle>,

    /// Handle for Timer G, which controls response retransmissions
    timer_g: Option<ManagedTimerHandle>,

    /// Current interval for Timer G, which doubles after each firing (up to T2)
    current_timer_g_interval: Option<Duration>, // For backoff

    /// Handle for Timer H, which controls transaction timeout waiting for ACK
    timer_h: Option<ManagedTimerHandle>,

    /// Handle for Timer I, which controls how long to wait in Confirmed state
    timer_i: Option<ManagedTimerHandle>,

    /// Handle for RFC 6026 Timer L, which bounds the Accepted state
    timer_l: Option<ManagedTimerHandle>,
}

/// Implements the TransactionLogic for Server INVITE transactions.
///
/// This struct contains the core logic for the INVITE server transaction state machine,
/// implementing the behavior defined in RFC 3261 Section 17.2.1.
#[derive(Debug, Clone, Default)]
struct ServerInviteLogic {
    _data_marker: std::marker::PhantomData<ServerTransactionData>,
    timer_factory: TimerFactory,
}

impl ServerInviteLogic {
    /// Starts Timer 100 (automatic 100 Trying response timer)
    ///
    /// According to RFC 3261 Section 17.2.1, if the TU does not send a provisional
    /// response within 200ms, the server transaction MUST send a 100 Trying response.
    async fn start_timer_100(
        &self,
        data: &Arc<ServerTransactionData>,
        timer_handles: &mut ServerInviteTimerHandles,
        command_tx: mpsc::Sender<InternalTransactionCommand>,
    ) {
        let tx_id = &data.id;
        let timer_config = &data.timer_config;

        // Start Timer 100 with 200ms interval
        let interval_100 = timer_config.timer_100_interval;
        if interval_100.is_zero() {
            trace!(id=%crate::transaction::safe_diagnostics::SafeTransactionKey::new(&tx_id), "Timer 100 disabled by transaction timer settings");
            return;
        }

        match timer_utils::start_transaction_timer_managed(
            self.timer_factory.timer_manager().as_ref(),
            tx_id,
            "100",
            TimerType::Timer100,
            interval_100,
            command_tx,
        )
        .await
        {
            Ok(handle) => {
                timer_handles.timer_100 = Some(handle);
                trace!(id=%crate::transaction::safe_diagnostics::SafeTransactionKey::new(&tx_id), interval=?interval_100, "Started Timer 100 for automatic 100 Trying");
            }
            Err(error) => {
                error!(id=%crate::transaction::safe_diagnostics::SafeTransactionKey::new(&tx_id), error=%crate::transaction::safe_diagnostics::SafeOpaqueError::new(&error), "Failed to start automatic 100 Trying timer");
            }
        }
    }

    /// Cancels Timer 100 (automatic 100 Trying response timer)
    ///
    /// This is called when the TU sends a provisional response, making the
    /// automatic 100 Trying response unnecessary.
    fn cancel_timer_100(&self, timer_handles: &mut ServerInviteTimerHandles) {
        if let Some(handle) = timer_handles.timer_100.take() {
            handle.abort();
            trace!("Cancelled Timer 100 (TU sent provisional response)");
        }
    }

    /// Handles Timer 100 (automatic 100 Trying) trigger
    ///
    /// When Timer 100 fires, the transaction should automatically send a 100 Trying
    /// response if the TU hasn't sent any provisional response yet.
    async fn handle_timer_100_trigger(
        &self,
        data: &Arc<ServerTransactionData>,
        _current_state: TransactionState,
        _command_tx: mpsc::Sender<InternalTransactionCommand>,
    ) -> Result<Option<TransactionState>> {
        let tx_id = &data.id;

        // The response cache mutex is also the per-transaction wire-write
        // serializer. Recheck state only after acquiring it and retain it
        // through the transport write, so a TU final response can never be
        // followed on the wire by this automatic provisional response.
        let mut last_response = data.last_response.lock().await;
        match data.state.get() {
            TransactionState::Proceeding if last_response.is_none() => {
                debug!(id=%crate::transaction::safe_diagnostics::SafeTransactionKey::new(&tx_id), "Timer 100 triggered, sending automatic 100 Trying response");
                let mut trying_response =
                    rvoip_sip_core::builder::SimpleResponseBuilder::response_from_request(
                        &data.request,
                        rvoip_sip_core::StatusCode::Trying,
                        Some("Trying"),
                    )
                    .build();
                crate::transaction::utils::stamp_response_via_with_source(
                    &mut trying_response,
                    data.remote_addr,
                );
                if let Err(e) = data
                    .transport
                    .send_message_via(
                        Message::Response(trying_response.clone()),
                        data.response_route.clone(),
                    )
                    .await
                {
                    error!(id=%crate::transaction::safe_diagnostics::SafeTransactionKey::new(&tx_id), error=%crate::transaction::safe_diagnostics::SafeOpaqueError::new(&e), "Failed to send automatic 100 Trying response");
                    drop(last_response);
                    common_logic::send_transport_error_event(tx_id, &data.events_tx).await;
                } else {
                    *last_response = Some(trying_response);
                    debug!(id=%crate::transaction::safe_diagnostics::SafeTransactionKey::new(&tx_id), "Sent automatic 100 Trying response per RFC 3261");
                }
            }
            TransactionState::Proceeding => {
                trace!(id=%crate::transaction::safe_diagnostics::SafeTransactionKey::new(&tx_id), "Timer 100 fired but TU already sent a response, ignoring");
            }
            _ => {
                trace!(id=%crate::transaction::safe_diagnostics::SafeTransactionKey::new(&tx_id), state=?data.state.get(), "Timer 100 fired in invalid state, ignoring");
            }
        }

        Ok(None)
    }

    /// Starts Timer G (response retransmission timer)
    ///
    /// According to RFC 3261 Section 17.2.1, Timer G controls retransmission of the final
    /// response in the Completed state. The initial interval is T1, and it
    /// doubles on each retransmission up to T2.
    async fn start_timer_g(
        &self,
        data: &Arc<ServerTransactionData>,
        timer_handles: &mut ServerInviteTimerHandles,
        command_tx: mpsc::Sender<InternalTransactionCommand>,
    ) {
        let tx_id = &data.id;
        let timer_config = &data.timer_config;

        // Start Timer G (retransmission) with initial interval T1
        let initial_interval_g = timer_handles
            .current_timer_g_interval
            .unwrap_or(timer_config.t1);

        // Use timer_utils to start the timer
        let timer_manager = self.timer_factory.timer_manager();
        match timer_utils::start_transaction_timer_managed(
            &timer_manager,
            tx_id,
            "G",
            TimerType::G,
            initial_interval_g,
            command_tx,
        )
        .await
        {
            Ok(handle) => {
                timer_handles.timer_g = Some(handle);
                trace!(id=%crate::transaction::safe_diagnostics::SafeTransactionKey::new(&tx_id), interval=?initial_interval_g, "Started Timer G for Completed state");
            }
            Err(e) => {
                error!(id=%crate::transaction::safe_diagnostics::SafeTransactionKey::new(&tx_id), error=%crate::transaction::safe_diagnostics::SafeOpaqueError::new(&e), "Failed to start Timer G");
            }
        }
    }

    /// Starts Timer H (transaction timeout for ACK)
    ///
    /// According to RFC 3261 Section 17.2.1, Timer H determines how long the server
    /// transaction will wait for an ACK before terminating. This protects against
    /// lost ACK messages or client failures.
    async fn start_timer_h(
        &self,
        data: &Arc<ServerTransactionData>,
        timer_handles: &mut ServerInviteTimerHandles,
        command_tx: mpsc::Sender<InternalTransactionCommand>,
    ) {
        let tx_id = &data.id;
        let timer_config = &data.timer_config;

        // Start Timer H
        let interval_h = timer_config.wait_time_h;

        // Use timer_utils to start the timer
        let timer_manager = self.timer_factory.timer_manager();
        match timer_utils::start_transaction_timer_managed(
            &timer_manager,
            tx_id,
            "H",
            TimerType::H,
            interval_h,
            command_tx,
        )
        .await
        {
            Ok(handle) => {
                timer_handles.timer_h = Some(handle);
                trace!(id=%crate::transaction::safe_diagnostics::SafeTransactionKey::new(&tx_id), interval=?interval_h, "Started Timer H for Completed state");
            }
            Err(e) => {
                error!(id=%crate::transaction::safe_diagnostics::SafeTransactionKey::new(&tx_id), error=%crate::transaction::safe_diagnostics::SafeOpaqueError::new(&e), "Failed to start Timer H");
            }
        }
    }

    /// Starts Timer I (wait time in Confirmed state)
    ///
    /// According to RFC 3261 Section 17.2.1, Timer I determines how long the server
    /// transaction will remain in the Confirmed state before terminating. This timer
    /// allows for catching any additional ACK retransmissions before the transaction terminates.
    async fn start_timer_i(
        &self,
        data: &Arc<ServerTransactionData>,
        timer_handles: &mut ServerInviteTimerHandles,
        command_tx: mpsc::Sender<InternalTransactionCommand>,
    ) {
        let tx_id = &data.id;
        let timer_config = &data.timer_config;

        // Start Timer I that automatically transitions to Terminated state when it fires
        let interval_i = timer_config.wait_time_i;

        // Use timer_utils to start the timer with transition
        let timer_manager = self.timer_factory.timer_manager();
        match timer_utils::start_timer_with_transition_managed(
            &timer_manager,
            tx_id,
            "I",
            TimerType::I,
            interval_i,
            command_tx,
            TransactionState::Terminated,
        )
        .await
        {
            Ok(handle) => {
                timer_handles.timer_i = Some(handle);
                trace!(id=%crate::transaction::safe_diagnostics::SafeTransactionKey::new(&tx_id), interval=?interval_i, "Started Timer I for Confirmed state");
            }
            Err(e) => {
                error!(id=%crate::transaction::safe_diagnostics::SafeTransactionKey::new(&tx_id), error=%crate::transaction::safe_diagnostics::SafeOpaqueError::new(&e), "Failed to start Timer I");
            }
        }
    }

    /// Start RFC 6026 Timer L for exactly 64*T1.  The shared TimerManager
    /// owns the deadline; this does not allocate a per-transaction sleeper.
    async fn start_timer_l(
        &self,
        data: &Arc<ServerTransactionData>,
        timer_handles: &mut ServerInviteTimerHandles,
        command_tx: mpsc::Sender<InternalTransactionCommand>,
    ) -> Result<()> {
        let tx_id = &data.id;
        let interval_l = data.timer_config.t1.saturating_mul(64);
        let timer_manager = self.timer_factory.timer_manager();
        match timer_utils::start_timer_with_transition_managed(
            &timer_manager,
            tx_id,
            "L",
            // Keep RFC 6026's new timer identity private in 0.3.2 so the
            // exhaustive public TimerType enum remains source-compatible.
            // The explicit "L" name below is what reaches the transaction.
            TimerType::Custom,
            interval_l,
            command_tx,
            TransactionState::Terminated,
        )
        .await
        {
            Ok(handle) => {
                timer_handles.timer_l = Some(handle);
                trace!(id=%crate::transaction::safe_diagnostics::SafeTransactionKey::new(tx_id), interval=?interval_l, "Started RFC 6026 Timer L for Accepted state");
                Ok(())
            }
            Err(error) => {
                error!(id=%crate::transaction::safe_diagnostics::SafeTransactionKey::new(tx_id), error=%crate::transaction::safe_diagnostics::SafeOpaqueError::new(&error), "Failed to start Timer L");
                Err(error)
            }
        }
    }

    /// Handles Timer G (response retransmission) trigger
    ///
    /// When Timer G fires, the transaction should retransmit the final response
    /// and restart Timer G with a doubled interval (capped by T2).
    async fn handle_timer_g_trigger(
        &self,
        data: &Arc<ServerTransactionData>,
        current_state: TransactionState,
        timer_handles: &mut ServerInviteTimerHandles,
        command_tx: mpsc::Sender<InternalTransactionCommand>,
    ) -> Result<Option<TransactionState>> {
        let tx_id = &data.id;
        let timer_config = &data.timer_config;

        match current_state {
            TransactionState::Completed => {
                debug!(id=%crate::transaction::safe_diagnostics::SafeTransactionKey::new(&tx_id), "Timer G triggered, retransmitting final response");

                // Retransmit the final response
                let response_guard = data.last_response.lock().await;
                if let Some(response) = &*response_guard {
                    if let Err(e) = data
                        .transport
                        .send_message_via(
                            Message::Response(response.clone()),
                            data.response_route.clone(),
                        )
                        .await
                    {
                        error!(id=%crate::transaction::safe_diagnostics::SafeTransactionKey::new(&tx_id), error=%crate::transaction::safe_diagnostics::SafeOpaqueError::new(&e), "Failed to retransmit response");
                        common_logic::send_transport_error_event(tx_id, &data.events_tx).await;
                        // RFC 6026: a response transport error does not
                        // destroy INVITE server transaction state. Timer H
                        // remains authoritative.
                        self.start_timer_g(data, timer_handles, command_tx).await;
                        return Ok(None);
                    }
                }
                drop(response_guard);

                // Update and restart Timer G with increased interval using the utility function
                let current_interval = timer_handles
                    .current_timer_g_interval
                    .unwrap_or(timer_config.t1);
                let new_interval =
                    timer_utils::calculate_backoff_interval(current_interval, timer_config);
                timer_handles.current_timer_g_interval = Some(new_interval);

                // Start new Timer G with the increased interval
                self.start_timer_g(data, timer_handles, command_tx).await;
            }
            _ => {
                trace!(id=%crate::transaction::safe_diagnostics::SafeTransactionKey::new(&tx_id), state=?current_state, "Timer G fired in invalid state, ignoring");
            }
        }

        Ok(None)
    }

    /// Handles Timer H (wait for ACK in Completed state) trigger
    ///
    /// When Timer H fires, the server has waited too long for an ACK and
    /// should terminate the transaction to prevent resource leakage.
    async fn handle_timer_h_trigger(
        &self,
        data: &Arc<ServerTransactionData>,
        current_state: TransactionState,
        _command_tx: mpsc::Sender<InternalTransactionCommand>,
    ) -> Result<Option<TransactionState>> {
        let tx_id = &data.id;

        match current_state {
            TransactionState::Completed => {
                warn!(id=%crate::transaction::safe_diagnostics::SafeTransactionKey::new(&tx_id), "Timer H (ACK Timeout) fired in Completed state");

                // Notify TU about timeout using common logic
                common_logic::send_transaction_timeout_event(tx_id, &data.events_tx).await;

                // Return state transition
                return Ok(Some(TransactionState::Terminated));
            }
            _ => {
                trace!(id=%crate::transaction::safe_diagnostics::SafeTransactionKey::new(&tx_id), state=?current_state, "Timer H fired in invalid state, ignoring");
            }
        }

        Ok(None)
    }

    /// Handles Timer I (wait for retransmissions in Confirmed state) trigger
    ///
    /// When Timer I fires, the transaction can safely terminate as any
    /// retransmitted ACKs would have been received by now.
    async fn handle_timer_i_trigger(
        &self,
        data: &Arc<ServerTransactionData>,
        current_state: TransactionState,
        _command_tx: mpsc::Sender<InternalTransactionCommand>,
    ) -> Result<Option<TransactionState>> {
        let tx_id = &data.id;

        match current_state {
            TransactionState::Confirmed => {
                debug!(id=%crate::transaction::safe_diagnostics::SafeTransactionKey::new(&tx_id), "Timer I fired in Confirmed state, terminating");
                Ok(Some(TransactionState::Terminated))
            }
            _ => {
                trace!(id=%crate::transaction::safe_diagnostics::SafeTransactionKey::new(&tx_id), state=?current_state, "Timer I fired in invalid state, ignoring");
                Ok(None)
            }
        }
    }

    async fn handle_timer_l_trigger(
        &self,
        data: &Arc<ServerTransactionData>,
        current_state: TransactionState,
    ) -> Result<Option<TransactionState>> {
        if data.state.is_accepted() {
            debug!(id=%crate::transaction::safe_diagnostics::SafeTransactionKey::new(&data.id), "RFC 6026 Timer L fired in private Accepted state");
            Ok(Some(TransactionState::Terminated))
        } else {
            trace!(id=%crate::transaction::safe_diagnostics::SafeTransactionKey::new(&data.id), state=?current_state, "Timer L fired outside Accepted state; ignoring stale deadline");
            Ok(None)
        }
    }

    /// Processes a retransmitted INVITE request
    ///
    /// According to RFC 3261 Section 17.2.1, if a retransmission of the original
    /// INVITE is received while in the Proceeding state, the server should
    /// retransmit the last provisional response.
    async fn process_invite_retransmission(
        &self,
        data: &Arc<ServerTransactionData>,
        _request: Request,
        current_state: TransactionState,
    ) -> Result<Option<TransactionState>> {
        let tx_id = &data.id;

        if data.state.is_accepted() {
            // RFC 6026 §7.1: absorb the retransmitted INVITE. The
            // transaction MUST NOT generate a 2xx retransmission; the TU owns
            // end-to-end 2xx reliability.
            debug!(id=%crate::transaction::safe_diagnostics::SafeTransactionKey::new(&tx_id), "Absorbed INVITE retransmission in private Accepted state");
            return Ok(None);
        }

        match current_state {
            TransactionState::Proceeding => {
                debug!(id=%crate::transaction::safe_diagnostics::SafeTransactionKey::new(&tx_id), "Received INVITE retransmission in Proceeding state");

                // Retransmit the last provisional response
                let last_response = data.last_response.lock().await;
                if let Some(response) = &*last_response {
                    if let Err(e) = data
                        .transport
                        .send_message_via(
                            Message::Response(response.clone()),
                            data.response_route.clone(),
                        )
                        .await
                    {
                        error!(id=%crate::transaction::safe_diagnostics::SafeTransactionKey::new(&tx_id), error=%crate::transaction::safe_diagnostics::SafeOpaqueError::new(&e), "Failed to retransmit response");
                        return Ok(None);
                    }
                }

                // No state transition needed for INVITE retransmission
                Ok(None)
            }
            _ => {
                // INVITE retransmissions in other states are ignored
                trace!(id=%crate::transaction::safe_diagnostics::SafeTransactionKey::new(&tx_id), state=?current_state, "Ignoring INVITE retransmission in state {:?}", current_state);
                Ok(None)
            }
        }
    }

    /// Processes an ACK request
    ///
    /// According to RFC 3261 Section 17.2.1, when a server receives an ACK in the
    /// Completed state, it should transition to the Confirmed state and start Timer I.
    /// This indicates the client has received the final response.
    async fn process_ack(
        &self,
        data: &Arc<ServerTransactionData>,
        request: Request,
        current_state: TransactionState,
    ) -> Result<Option<TransactionState>> {
        let tx_id = &data.id;

        if data.state.is_accepted() {
            // RFC 6026: ACK for a 2xx remains end-to-end and is passed to the
            // TU; it does not terminate Timer L.
            let _ = data
                .events_tx
                .send(TransactionEvent::AckRequest {
                    transaction_id: tx_id.clone(),
                    request,
                    source: data.remote_addr,
                })
                .await;
            return Ok(None);
        }

        match current_state {
            TransactionState::Completed => {
                debug!(id=%crate::transaction::safe_diagnostics::SafeTransactionKey::new(&tx_id), "Received ACK in Completed state");

                // Notify TU about ACK
                let _ = data
                    .events_tx
                    .send(TransactionEvent::AckReceived {
                        transaction_id: tx_id.clone(),
                        request: request.clone(),
                    })
                    .await;

                // Transition to Confirmed state
                Ok(Some(TransactionState::Confirmed))
            }
            TransactionState::Confirmed => {
                // ACK retransmission, already in Confirmed state
                trace!(id=%crate::transaction::safe_diagnostics::SafeTransactionKey::new(&tx_id), "Received duplicate ACK in Confirmed state, ignoring");
                Ok(None)
            }
            _ => {
                warn!(id=%crate::transaction::safe_diagnostics::SafeTransactionKey::new(&tx_id), state=?current_state, "Received ACK in unexpected state");
                Ok(None)
            }
        }
    }

    /// Processes a CANCEL request
    ///
    /// According to RFC 3261 Section 9.2, when a server receives a CANCEL request,
    /// it should attempt to match it to an existing INVITE transaction. If the transaction
    /// is in the Proceeding state, the server should send a 200 OK for the CANCEL and
    /// then a 487 (Request Terminated) for the INVITE.
    async fn process_cancel(
        &self,
        data: &Arc<ServerTransactionData>,
        request: Request,
        current_state: TransactionState,
    ) -> Result<Option<TransactionState>> {
        let tx_id = &data.id;

        match current_state {
            TransactionState::Proceeding => {
                debug!(id=%crate::transaction::safe_diagnostics::SafeTransactionKey::new(&tx_id), "Received CANCEL in Proceeding state");

                // Notify TU about CANCEL
                let _ = data
                    .events_tx
                    .send(TransactionEvent::CancelReceived {
                        transaction_id: tx_id.clone(),
                        cancel_request: request.clone(),
                    })
                    .await;

                // No state transition needed for CANCEL
                Ok(None)
            }
            _ => {
                trace!(id=%crate::transaction::safe_diagnostics::SafeTransactionKey::new(&tx_id), state=?current_state, "Ignoring CANCEL in non-proceeding state");
                Ok(None)
            }
        }
    }
}

#[async_trait::async_trait]
impl TransactionLogic<ServerTransactionData, ServerInviteTimerHandles> for ServerInviteLogic {
    fn kind(&self) -> TransactionKind {
        TransactionKind::InviteServer
    }

    fn initial_state(&self) -> TransactionState {
        TransactionState::Proceeding
    }

    fn timer_settings<'a>(data: &'a Arc<ServerTransactionData>) -> &'a TimerSettings {
        &data.timer_config
    }

    async fn send_server_response(
        &self,
        data: &Arc<ServerTransactionData>,
        mut response: Response,
        current_state: TransactionState,
        _timer_handles: &mut ServerInviteTimerHandles,
    ) -> Result<crate::transaction::logic::ServerResponseDisposition> {
        let is_provisional = response.status().is_provisional();
        let is_success = response.status().is_success();
        let accepted_2xx = data.state.is_accepted() && is_success && !is_provisional;
        crate::transaction::utils::stamp_response_via_with_source(&mut response, data.remote_addr);

        let mut response_guard = data.last_response.lock().await;
        let valid_state = current_state == TransactionState::Proceeding || accepted_2xx;
        let prior_final_blocks_write = !accepted_2xx
            && response_guard
                .as_ref()
                .is_some_and(|prior| !prior.status().is_provisional());
        if !valid_state || prior_final_blocks_write {
            if !is_provisional && !accepted_2xx {
                data.mark_final_response_failed_before_write();
            }
            return Err(Error::Other(format!(
                "cannot send INVITE server response in {current_state:?} state"
            )));
        }

        if !is_provisional {
            *response_guard = Some(response.clone());
            if !accepted_2xx {
                data.mark_final_response_write_in_flight();
            }
        }

        let owner = data
            .transaction_admission_owner
            .get()
            .filter(|_| is_success);
        if let Some(owner) = owner {
            owner.begin_invite_2xx();
        }

        let write_result = data
            .transport
            .send_message_via(
                Message::Response(response.clone()),
                data.response_route.clone(),
            )
            .await;
        if is_success && !is_provisional && !accepted_2xx {
            // The wire result cannot undo RFC 6026 retention. A first 2xx
            // enters private Accepted even when its transport result is
            // wire-unknown.
            data.state.request_accepted();
        }
        if let Err(error) = write_result {
            if !is_provisional && !accepted_2xx {
                data.mark_final_response_failed_after_write_boundary();
            }
            drop(response_guard);
            // RFC 6026 requires the INVITE server transaction to retain its
            // current/next RFC state after a response transport error.
            common_logic::send_transport_error_event(&data.id, &data.events_tx).await;
            return Err(Error::transport_error(error, "Failed to send response"));
        }

        if let Some(owner) = owner {
            owner.invite_2xx_written();
        }

        if is_provisional {
            *response_guard = Some(response);
        } else if !accepted_2xx {
            data.mark_final_response_wire_written();
        }
        drop(response_guard);

        let next_state = if is_provisional {
            None
        } else if is_success {
            (!accepted_2xx).then_some(TransactionState::Terminated)
        } else {
            Some(TransactionState::Completed)
        };
        Ok(crate::transaction::logic::ServerResponseDisposition {
            next_state,
            cancel_timer_100: true,
        })
    }

    fn cancel_all_specific_timers(&self, timer_handles: &mut ServerInviteTimerHandles) {
        if let Some(handle) = timer_handles.timer_100.take() {
            handle.abort();
        }
        if let Some(handle) = timer_handles.timer_g.take() {
            handle.abort();
        }
        if let Some(handle) = timer_handles.timer_h.take() {
            handle.abort();
        }
        if let Some(handle) = timer_handles.timer_i.take() {
            handle.abort();
        }
        if let Some(handle) = timer_handles.timer_l.take() {
            handle.abort();
        }
        // Reset current_timer_g_interval
        timer_handles.current_timer_g_interval = None;
    }

    async fn on_enter_state(
        &self,
        data: &Arc<ServerTransactionData>,
        new_state: TransactionState,
        _previous_state: TransactionState,
        timer_handles: &mut ServerInviteTimerHandles,
        command_tx: mpsc::Sender<InternalTransactionCommand>,
    ) -> Result<()> {
        let tx_id = &data.id;

        match new_state {
            TransactionState::Proceeding => {
                debug!(id=%crate::transaction::safe_diagnostics::SafeTransactionKey::new(&tx_id), "Entered Proceeding state");

                // **RFC 3261 COMPLIANCE**: Start automatic 100 Trying timer
                // RFC 3261 Section 17.2.1: "If the TU does not send a provisional response
                // within 200ms, the server transaction MUST send a 100 Trying response."
                self.start_timer_100(data, timer_handles, command_tx.clone())
                    .await;
            }
            TransactionState::Completed => {
                debug!(id=%crate::transaction::safe_diagnostics::SafeTransactionKey::new(&tx_id), "Entered Completed state, starting Timers G and H");

                // Cancel Timer 100 if still running (TU sent a response)
                self.cancel_timer_100(timer_handles);

                // Start Timer G (response retransmission)
                self.start_timer_g(data, timer_handles, command_tx.clone())
                    .await;

                // Start Timer H (ACK timeout)
                self.start_timer_h(data, timer_handles, command_tx).await;
            }
            TransactionState::Confirmed => {
                debug!(id=%crate::transaction::safe_diagnostics::SafeTransactionKey::new(&tx_id), "Entered Confirmed state, starting Timer I");

                // Cancel Timers G and H
                if let Some(handle) = timer_handles.timer_g.take() {
                    handle.abort();
                }
                if let Some(handle) = timer_handles.timer_h.take() {
                    handle.abort();
                }

                // Start Timer I (wait for retransmissions)
                self.start_timer_i(data, timer_handles, command_tx).await;
            }
            TransactionState::Terminated => {
                if data.state.is_accepted() {
                    debug!(id=%crate::transaction::safe_diagnostics::SafeTransactionKey::new(&tx_id), "Entered private RFC 6026 Accepted state, compacting through Timer L");
                    self.cancel_timer_100(timer_handles);
                    let interval_l = data.timer_config.t1.saturating_mul(64);
                    if Arc::clone(data).schedule_compact_timer_l(interval_l).await {
                        return Ok(());
                    }
                    // Failing to install L must not leave an immortal private
                    // Accepted transaction. The full runner is the bounded
                    // compatibility fallback when no managed scheduler exists.
                    self.start_timer_l(data, timer_handles, command_tx).await?;
                    return Ok(());
                }
                debug!(id=%crate::transaction::safe_diagnostics::SafeTransactionKey::new(&tx_id), "Entered Terminated state, canceling all timers");

                // Cancel all timers
                self.cancel_all_specific_timers(timer_handles);
            }
            _ => {
                trace!(id=%crate::transaction::safe_diagnostics::SafeTransactionKey::new(&tx_id), state=?new_state, "Entered state with no specific timer actions");
            }
        }

        Ok(())
    }

    async fn handle_timer(
        &self,
        data: &Arc<ServerTransactionData>,
        timer_name: &str,
        current_state: TransactionState,
        timer_handles: &mut ServerInviteTimerHandles,
    ) -> Result<Option<TransactionState>> {
        let tx_id = &data.id;

        // Clear the timer handle since it fired
        match timer_name {
            "100" => {
                timer_handles.timer_100.take();
            }
            "G" => {
                timer_handles.timer_g.take();
            }
            "H" => {
                timer_handles.timer_h.take();
            }
            "I" => {
                timer_handles.timer_i.take();
            }
            "L" => {
                timer_handles.timer_l.take();
            }
            _ => {}
        }

        // Send timer triggered event using common logic
        common_logic::send_timer_triggered_event(tx_id, timer_name, &data.events_tx).await;

        // Use the command_tx from data
        let self_command_tx = data.cmd_tx.clone();

        match timer_name {
            "100" => {
                self.handle_timer_100_trigger(data, current_state, self_command_tx)
                    .await
            }
            "G" => {
                self.handle_timer_g_trigger(data, current_state, timer_handles, self_command_tx)
                    .await
            }
            "H" => {
                self.handle_timer_h_trigger(data, current_state, self_command_tx)
                    .await
            }
            "I" => {
                self.handle_timer_i_trigger(data, current_state, self_command_tx)
                    .await
            }
            "L" => self.handle_timer_l_trigger(data, current_state).await,
            _ => {
                warn!(id=%crate::transaction::safe_diagnostics::SafeTransactionKey::new(&tx_id), timer_class=%crate::transaction::safe_diagnostics::SafeTimerName::new(timer_name), timer_len=timer_name.len(), "Unknown timer triggered for ServerInvite");
                Ok(None)
            }
        }
    }

    async fn process_message(
        &self,
        data: &Arc<ServerTransactionData>,
        message: Message,
        current_state: TransactionState,
        _timer_handles: &mut ServerInviteTimerHandles,
    ) -> Result<Option<TransactionState>> {
        let tx_id = &data.id;

        match message {
            Message::Request(request) => {
                let method = request.method();

                match method {
                    Method::Invite => {
                        self.process_invite_retransmission(data, request, current_state)
                            .await
                    }
                    Method::Ack => self.process_ack(data, request, current_state).await,
                    Method::Cancel => self.process_cancel(data, request, current_state).await,
                    _ => {
                        warn!(id=%crate::transaction::safe_diagnostics::SafeTransactionKey::new(&tx_id), method=%crate::transaction::safe_diagnostics::SafeMethod::new(&method), "Received unexpected request method");
                        Ok(None)
                    }
                }
            }
            Message::Response(_) => {
                warn!(id=%crate::transaction::safe_diagnostics::SafeTransactionKey::new(&tx_id), "Server transaction received a Response, ignoring");
                Ok(None)
            }
        }
    }
}

impl ServerInviteTransaction {
    /// Serialize transaction-user dialog setup for this exact INVITE wire
    /// generation. Transport retransmissions and concurrent direct API
    /// delivery must observe one transaction-to-dialog owner.
    pub(crate) fn dialog_setup_lock(&self) -> Arc<Mutex<()>> {
        self.dialog_setup_lock.clone()
    }

    /// Creates a new server INVITE transaction.
    ///
    /// This method creates a new INVITE server transaction with the specified parameters.
    /// It validates that the request is an INVITE, initializes the transaction data, and
    /// spawns the transaction runner task.
    ///
    /// According to RFC 3261 Section 17.2.1, INVITE server transactions start in the Proceeding state.
    ///
    /// # Arguments
    ///
    /// * `id` - The unique identifier for this transaction
    /// * `request` - The INVITE request that initiated this transaction
    /// * `remote_addr` - The address to which responses should be sent
    /// * `transport` - The transport layer to use for sending messages
    /// * `events_tx` - The channel for sending events to the Transaction User
    /// * `timer_config_override` - Optional custom timer settings
    ///
    /// # Returns
    ///
    /// A Result containing the new ServerInviteTransaction or an error
    pub fn new(
        id: TransactionKey,
        request: Request,
        remote_addr: SocketAddr,
        transport: Arc<dyn Transport>,
        events_tx: mpsc::Sender<TransactionEvent>,
        timer_config_override: Option<TimerSettings>,
    ) -> Result<Self> {
        Self::new_with_command_channel_capacity(
            id,
            request,
            remote_addr,
            transport,
            events_tx,
            timer_config_override,
            DEFAULT_TRANSACTION_COMMAND_CHANNEL_CAPACITY,
        )
    }

    /// Create a new server INVITE transaction with a configured command-channel
    /// capacity.
    pub fn new_with_command_channel_capacity(
        id: TransactionKey,
        request: Request,
        remote_addr: SocketAddr,
        transport: Arc<dyn Transport>,
        events_tx: mpsc::Sender<TransactionEvent>,
        timer_config_override: Option<TimerSettings>,
        command_channel_capacity: usize,
    ) -> Result<Self> {
        Self::new_with_response_route_and_command_channel_capacity(
            id,
            request,
            TransportRoute::new(remote_addr),
            transport,
            events_tx,
            timer_config_override,
            command_channel_capacity,
        )
    }

    /// Create a server INVITE transaction bound to the exact ingress route.
    pub fn new_with_response_route_and_command_channel_capacity(
        id: TransactionKey,
        request: Request,
        response_route: TransportRoute,
        transport: Arc<dyn Transport>,
        events_tx: impl Into<crate::transaction::event_sender::TransactionEventSender>,
        timer_config_override: Option<TimerSettings>,
        command_channel_capacity: usize,
    ) -> Result<Self> {
        let timer_manager = Arc::new(TimerManager::new(timer_config_override.clone()));
        Self::new_with_response_route_command_capacity_and_timer_manager(
            id,
            request,
            response_route.destination,
            response_route,
            transport,
            events_tx,
            timer_config_override,
            command_channel_capacity,
            timer_manager,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new_with_response_route_command_capacity_and_timer_manager(
        id: TransactionKey,
        request: Request,
        remote_addr: SocketAddr,
        response_route: TransportRoute,
        transport: Arc<dyn Transport>,
        events_tx: impl Into<crate::transaction::event_sender::TransactionEventSender>,
        timer_config_override: Option<TimerSettings>,
        command_channel_capacity: usize,
        timer_manager: Arc<TimerManager>,
    ) -> Result<Self> {
        if request.method() != Method::Invite {
            return Err(Error::Other(
                "Request must be INVITE for INVITE server transaction".to_string(),
            ));
        }

        let timer_config = timer_config_override.unwrap_or_default();
        let (cmd_tx, local_cmd_rx) = mpsc::channel(command_channel_capacity.max(1));

        let data = Arc::new(ServerTransactionData {
            id: id.clone(),
            state: Arc::new(AtomicTransactionState::new(TransactionState::Proceeding)),
            lifecycle: Arc::new(std::sync::atomic::AtomicU8::new(0)), // TransactionLifecycle::Active
            request: Arc::new(request),
            last_response: Arc::new(Mutex::new(None)),
            final_response_wire_written: std::sync::atomic::AtomicBool::new(false),
            final_response_supervision_state: std::sync::atomic::AtomicU64::new(0),
            final_response_supervision_notify: tokio::sync::Notify::new(),
            remote_addr,
            response_route,
            transport,
            events_tx: events_tx.into(),
            cmd_tx: cmd_tx.clone(),
            event_loop_handle: Arc::new(Mutex::new(None)),
            termination_cleanup_tx: std::sync::OnceLock::new(),
            lifecycle_scheduler: std::sync::OnceLock::new(),
            compact_retention_reservation: std::sync::OnceLock::new(),
            transaction_admission_owner: std::sync::OnceLock::new(),
            manager_admission_lifecycle: std::sync::OnceLock::new(),
            terminal_event_publication:
                crate::transaction::event_sender::TerminalEventPublication::new(),
            timer_config: timer_config.clone(),
        });

        let logic = Arc::new(ServerInviteLogic {
            _data_marker: std::marker::PhantomData,
            timer_factory: TimerFactory::new(Some(timer_config), timer_manager),
        });

        let data_for_runner = data.clone();
        // The receiver has exactly one owner: the transaction runner. Keeping
        // it out of `ServerTransactionData` avoids a second mutex/Arc and the
        // dummy replacement receiver that used to be allocated per server
        // transaction.
        let event_loop_handle = tokio::spawn(async move {
            run_transaction_loop(data_for_runner, logic, local_cmd_rx).await;
        });

        // Store the handle for cleanup
        if let Ok(mut handle_guard) = data.event_loop_handle.try_lock() {
            *handle_guard = Some(event_loop_handle);
        }

        Ok(Self {
            data,
            dialog_setup_lock: Arc::new(Mutex::new(())),
        })
    }
}

impl CommonServerTransaction for ServerInviteTransaction {
    fn data(&self) -> &Arc<ServerTransactionData> {
        &self.data
    }
}

impl Transaction for ServerInviteTransaction {
    fn id(&self) -> &TransactionKey {
        &self.data.id
    }

    fn kind(&self) -> TransactionKind {
        TransactionKind::InviteServer
    }

    fn state(&self) -> TransactionState {
        self.data.state.get()
    }

    fn is_protocol_terminated(&self) -> bool {
        self.data.state.is_protocol_terminated()
    }

    fn remote_addr(&self) -> SocketAddr {
        self.data.remote_addr
    }

    fn matches(&self, message: &Message) -> bool {
        utils::transaction_key_from_message(message)
            .map(|key| key == self.data.id)
            .unwrap_or(false)
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl TransactionAsync for ServerInviteTransaction {
    fn process_event<'a>(
        &'a self,
        event_type: &'a str,
        message: Option<Message>,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>> {
        Box::pin(async move {
            match event_type {
                "request" => {
                    if let Some(Message::Request(request)) = message {
                        self.process_request(request).await
                    } else {
                        Err(Error::Other("Expected Request message".to_string()))
                    }
                }
                "response" => {
                    if let Some(Message::Response(response)) = message {
                        self.send_response(response).await
                    } else {
                        Err(Error::Other("Expected Response message".to_string()))
                    }
                }
                _ => Err(Error::Other(format!(
                    "Unhandled event type: {}",
                    event_type
                ))),
            }
        })
    }

    fn send_command<'a>(
        &'a self,
        cmd: InternalTransactionCommand,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>> {
        let data = self.data.clone();

        Box::pin(async move {
            data.cmd_tx
                .send(cmd)
                .await
                .map_err(|e| Error::Other(format!("Failed to send command: {}", e)))
        })
    }

    fn original_request<'a>(
        &'a self,
    ) -> Pin<Box<dyn Future<Output = Option<Request>> + Send + 'a>> {
        Box::pin(async move { Some((*self.data.request).clone()) })
    }

    fn last_response<'a>(&'a self) -> Pin<Box<dyn Future<Output = Option<Response>> + Send + 'a>> {
        Box::pin(async move { self.data.last_response.lock().await.clone() })
    }
}

impl ServerTransaction for ServerInviteTransaction {
    fn process_request(
        &self,
        request: Request,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + '_>> {
        let data = self.data.clone();

        Box::pin(async move {
            data.cmd_tx
                .send(InternalTransactionCommand::ProcessMessage(
                    Message::Request(request),
                ))
                .await
                .map_err(|e| Error::Other(format!("Failed to send command: {}", e)))?;

            Ok(())
        })
    }

    fn send_response(
        &self,
        response: Response,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + '_>> {
        let data = self.data.clone();

        Box::pin(async move {
            let final_response = !response.status().is_provisional();
            let accepted_invite_2xx =
                final_response && response.status().is_success() && data.state.is_accepted();
            if final_response && !accepted_invite_2xx && !data.begin_final_response_supervision() {
                return Err(Error::Other(
                    "final server response is already supervised".to_string(),
                ));
            }
            let operation = match crate::transaction::server::SupervisedServerResponse::new(
                Arc::clone(&data),
                response,
            ) {
                Ok(operation) => operation,
                Err(error) => {
                    if final_response {
                        data.mark_final_response_failed_before_write();
                    }
                    return Err(error);
                }
            };
            if let Err(error) = data
                .cmd_tx
                .send(InternalTransactionCommand::SupervisedServerResponse(
                    Arc::clone(&operation),
                ))
                .await
            {
                if final_response {
                    data.mark_final_response_failed_before_write();
                }
                return Err(Error::Other(format!(
                    "Failed to enqueue supervised server response: {error}"
                )));
            }
            operation.wait().await
        })
    }

    // Add the required last_response implementation for ServerTransaction
    fn last_response(&self) -> Option<Response> {
        // Return the last response from the last_response field
        // We use try_lock() instead of lock() to avoid blocking
        // If the lock is already held, we return None
        self.data.last_response.try_lock().ok()?.clone()
    }

    // Implement the synchronous original request accessor
    fn original_request_sync(&self) -> Option<Request> {
        // `Arc<Request>` — no lock needed.
        Some((*self.data.request).clone())
    }

    fn original_request_matches_dialog(
        &self,
        call_id: &str,
        from_tag: &str,
        to_tag: Option<&str>,
    ) -> bool {
        let request = &self.data.request;
        let Some(req_call_id) = request.call_id() else {
            return false;
        };
        if req_call_id.value() != call_id {
            return false;
        }
        let Some(req_from) = request.from_tag() else {
            return false;
        };
        if req_from != from_tag {
            return false;
        }
        match (request.to_tag(), to_tag) {
            (Some(req_to), Some(ack_to)) => req_to == ack_to,
            _ => true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transaction::runner::HasLifecycle;
    use rvoip_sip_core::builder::{SimpleRequestBuilder, SimpleResponseBuilder};
    use rvoip_sip_core::types::status::StatusCode;
    use std::collections::VecDeque;
    use std::str::FromStr;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::sync::Notify;
    use tokio::time::timeout as TokioTimeout;

    #[derive(Debug, Clone)]
    struct UnitTestMockTransport {
        sent_messages: Arc<Mutex<VecDeque<(Message, SocketAddr)>>>,
        local_addr: SocketAddr,
        message_sent_notifier: Arc<Notify>,
        fail_next_send: Arc<AtomicBool>,
    }

    impl UnitTestMockTransport {
        fn new(local_addr_str: &str) -> Self {
            Self {
                sent_messages: Arc::new(Mutex::new(VecDeque::new())),
                local_addr: SocketAddr::from_str(local_addr_str).unwrap(),
                message_sent_notifier: Arc::new(Notify::new()),
                fail_next_send: Arc::new(AtomicBool::new(false)),
            }
        }

        async fn get_sent_message(&self) -> Option<(Message, SocketAddr)> {
            self.sent_messages.lock().await.pop_front()
        }

        async fn wait_for_message_sent(
            &self,
            duration: Duration,
        ) -> std::result::Result<(), tokio::time::error::Elapsed> {
            TokioTimeout(duration, self.message_sent_notifier.notified()).await
        }

        fn fail_next_send(&self) {
            self.fail_next_send.store(true, Ordering::Release);
        }
    }

    #[async_trait::async_trait]
    impl Transport for UnitTestMockTransport {
        fn local_addr(&self) -> std::result::Result<SocketAddr, rvoip_sip_transport::Error> {
            Ok(self.local_addr)
        }

        async fn send_message(
            &self,
            message: Message,
            destination: SocketAddr,
        ) -> std::result::Result<(), rvoip_sip_transport::Error> {
            if self.fail_next_send.swap(false, Ordering::AcqRel) {
                return Err(rvoip_sip_transport::Error::ProtocolError(
                    "injected INVITE response transport failure".into(),
                ));
            }
            self.sent_messages
                .lock()
                .await
                .push_back((message.clone(), destination));
            self.message_sent_notifier.notify_one();
            Ok(())
        }

        async fn close(&self) -> std::result::Result<(), rvoip_sip_transport::Error> {
            Ok(())
        }

        fn is_closed(&self) -> bool {
            false
        }
    }

    struct TestSetup {
        transaction: ServerInviteTransaction,
        mock_transport: Arc<UnitTestMockTransport>,
        tu_events_rx: mpsc::Receiver<TransactionEvent>,
    }

    async fn setup_test_environment() -> TestSetup {
        let local_addr = "127.0.0.1:5090";
        let remote_addr = SocketAddr::from_str("127.0.0.1:5070").unwrap();
        let mock_transport = Arc::new(UnitTestMockTransport::new(local_addr));
        let (tu_events_tx, tu_events_rx) = mpsc::channel(100);

        let builder = SimpleRequestBuilder::new(Method::Invite, "sip:bob@target.com")
            .expect("Failed to create SimpleRequestBuilder")
            .from("Alice", "sip:alice@atlanta.com", Some("fromtag"))
            .to("Bob", "sip:bob@target.com", None)
            .call_id("callid-invite-server-test")
            .cseq(1);

        let via_branch = format!("z9hG4bK.{}", uuid::Uuid::new_v4().as_simple());
        let builder = builder.via(remote_addr.to_string().as_str(), "UDP", Some(&via_branch));

        let request = builder.build();

        let tx_key =
            TransactionKey::from_request(&request).expect("Failed to create tx key from request");

        let settings = TimerSettings {
            t1: Duration::from_millis(50),
            t2: Duration::from_millis(100),
            transaction_timeout: Duration::from_millis(200),
            wait_time_h: Duration::from_millis(100),
            wait_time_i: Duration::from_millis(100),
            ..Default::default()
        };

        let transaction = ServerInviteTransaction::new(
            tx_key,
            request,
            remote_addr,
            mock_transport.clone() as Arc<dyn Transport>,
            tu_events_tx,
            Some(settings),
        )
        .unwrap();

        TestSetup {
            transaction,
            mock_transport,
            tu_events_rx,
        }
    }

    fn build_simple_response(status_code: StatusCode, original_request: &Request) -> Response {
        SimpleResponseBuilder::response_from_request(
            original_request,
            status_code,
            Some(status_code.reason_phrase()),
        )
        .build()
    }

    #[tokio::test]
    async fn test_server_invite_creation() {
        let setup = setup_test_environment().await;
        assert_eq!(setup.transaction.state(), TransactionState::Proceeding);
        assert!(setup
            .transaction
            .data
            .event_loop_handle
            .lock()
            .await
            .is_some());
    }

    #[tokio::test]
    async fn test_server_invite_send_provisional_response() {
        let setup = setup_test_environment().await;

        // Create a provisional response
        let original_request = (*setup.transaction.data.request).clone();
        let prov_response = build_simple_response(StatusCode::Ringing, &original_request);

        // Send the response
        setup
            .transaction
            .send_response(prov_response.clone())
            .await
            .expect("send_response failed");

        // Wait for the response to be sent
        setup
            .mock_transport
            .wait_for_message_sent(Duration::from_millis(100))
            .await
            .expect("Response should be sent quickly");

        // Check sent message
        let sent_msg_info = setup.mock_transport.get_sent_message().await;
        assert!(sent_msg_info.is_some(), "Response should have been sent");
        if let Some((msg, dest)) = sent_msg_info {
            assert!(msg.is_response());
            if let Message::Response(resp) = msg {
                assert_eq!(resp.status_code(), StatusCode::Ringing.as_u16());
            }
            assert_eq!(dest, setup.transaction.remote_addr());
        }

        // We should stay in Proceeding state for provisional responses
        assert_eq!(setup.transaction.state(), TransactionState::Proceeding);
    }

    #[tokio::test]
    async fn test_server_invite_send_final_error_response() {
        let mut setup = setup_test_environment().await;

        // Create a final response
        let original_request = (*setup.transaction.data.request).clone();
        let final_response = build_simple_response(StatusCode::NotFound, &original_request);

        // Send the response
        setup
            .transaction
            .send_response(final_response.clone())
            .await
            .expect("send_response failed");

        // Wait for the response to be sent
        setup
            .mock_transport
            .wait_for_message_sent(Duration::from_millis(100))
            .await
            .expect("Response should be sent quickly");

        // Check sent message
        let sent_msg_info = setup.mock_transport.get_sent_message().await;
        assert!(sent_msg_info.is_some(), "Response should have been sent");
        if let Some((msg, dest)) = sent_msg_info {
            assert!(msg.is_response());
            if let Message::Response(resp) = msg {
                assert_eq!(resp.status_code(), StatusCode::NotFound.as_u16());
            }
            assert_eq!(dest, setup.transaction.remote_addr());
        }

        // Check for state transition event
        match TokioTimeout(Duration::from_millis(100), setup.tu_events_rx.recv()).await {
            Ok(Some(TransactionEvent::StateChanged {
                transaction_id,
                previous_state,
                new_state,
            })) => {
                assert_eq!(transaction_id, *setup.transaction.id());
                assert_eq!(previous_state, TransactionState::Proceeding);
                assert_eq!(new_state, TransactionState::Completed);
            }
            Ok(Some(other_event)) => panic!("Unexpected event: {:?}", other_event),
            _ => panic!("Expected StateChanged event"),
        }

        // Check state
        assert_eq!(setup.transaction.state(), TransactionState::Completed);

        // Wait for Timer G to trigger a retransmission
        setup
            .mock_transport
            .wait_for_message_sent(Duration::from_millis(100))
            .await
            .expect("Response should be retransmitted");
        let retrans_msg_info = setup.mock_transport.get_sent_message().await;
        assert!(
            retrans_msg_info.is_some(),
            "Response should have been retransmitted"
        );
    }

    #[tokio::test]
    async fn test_server_invite_send_success_response() {
        let setup = setup_test_environment().await;

        // Create a 2xx response
        let original_request = (*setup.transaction.data.request).clone();
        let success_response = build_simple_response(StatusCode::Ok, &original_request);

        // Send the response
        setup
            .transaction
            .send_response(success_response.clone())
            .await
            .expect("send_response failed");

        // Wait for the response to be sent
        setup
            .mock_transport
            .wait_for_message_sent(Duration::from_millis(100))
            .await
            .expect("Response should be sent quickly");

        // Give the transaction time to process and transition states
        tokio::time::sleep(Duration::from_millis(100)).await;

        // RFC 6026 retains the server transaction privately through Timer L
        // while the patch-compatible public state remains Terminated.
        assert_eq!(setup.transaction.state(), TransactionState::Terminated);
        assert!(setup.transaction.data.state.is_accepted());
    }

    #[tokio::test(start_paused = true)]
    async fn accepted_server_invite_timer_l_is_exactly_64_t1() {
        let setup = setup_test_environment().await;
        let original_request = (*setup.transaction.data.request).clone();
        setup
            .transaction
            .send_response(build_simple_response(StatusCode::Ok, &original_request))
            .await
            .expect("initial 2xx");
        assert_eq!(setup.transaction.state(), TransactionState::Terminated);
        assert!(setup.transaction.data.state.is_accepted());

        tokio::time::advance(Duration::from_millis(3_199)).await;
        tokio::task::yield_now().await;
        assert!(setup.transaction.data.state.is_accepted());
        assert!(!setup.transaction.data.state.is_protocol_terminated());

        tokio::time::advance(Duration::from_millis(1)).await;
        for _ in 0..8 {
            tokio::task::yield_now().await;
            if !setup.transaction.data.state.is_accepted() {
                break;
            }
        }
        assert_eq!(setup.transaction.state(), TransactionState::Terminated);
        assert!(!setup.transaction.data.state.is_accepted());
        assert!(setup.transaction.data.state.is_protocol_terminated());
    }

    #[tokio::test]
    async fn accepted_server_invite_sends_every_tu_2xx_and_absorbs_invite() {
        let mut setup = setup_test_environment().await;
        let original_request = (*setup.transaction.data.request).clone();
        let success = build_simple_response(StatusCode::Ok, &original_request);

        setup
            .transaction
            .send_response(success.clone())
            .await
            .expect("first 2xx");
        setup
            .transaction
            .send_response(success)
            .await
            .expect("retransmitted TU 2xx");
        assert_eq!(setup.transaction.state(), TransactionState::Terminated);
        assert!(setup.transaction.data.state.is_accepted());
        assert!(setup.mock_transport.get_sent_message().await.is_some());
        assert!(setup.mock_transport.get_sent_message().await.is_some());

        setup
            .transaction
            .process_request(original_request)
            .await
            .expect("retransmitted INVITE");
        tokio::task::yield_now().await;
        assert!(
            setup.mock_transport.get_sent_message().await.is_none(),
            "Accepted server transaction must absorb INVITE without generating a 2xx"
        );

        let ack_request = SimpleRequestBuilder::new(Method::Ack, "sip:bob@target.com")
            .unwrap()
            .from("Alice", "sip:alice@atlanta.com", Some("fromtag"))
            .to("Bob", "sip:bob@target.com", None)
            .call_id("callid-invite-server-test")
            .cseq(1)
            .via(
                setup.transaction.remote_addr().to_string().as_str(),
                "UDP",
                Some(setup.transaction.id().branch.as_str()),
            )
            .build();
        setup
            .transaction
            .process_request(ack_request)
            .await
            .expect("Accepted ACK");
        let ack_seen = TokioTimeout(Duration::from_secs(1), async {
            while let Some(event) = setup.tu_events_rx.recv().await {
                if matches!(event, TransactionEvent::AckRequest { .. }) {
                    return true;
                }
            }
            false
        })
        .await
        .expect("ACK event wait");
        assert!(ack_seen, "Accepted ACK must be passed to the TU");
        assert_eq!(setup.transaction.state(), TransactionState::Terminated);
        assert!(setup.transaction.data.state.is_accepted());
    }

    #[tokio::test(start_paused = true)]
    async fn invite_2xx_transport_errors_retain_accepted_until_timer_l() {
        let setup = setup_test_environment().await;
        let original_request = (*setup.transaction.data.request).clone();
        let success = build_simple_response(StatusCode::Ok, &original_request);

        setup.mock_transport.fail_next_send();
        assert!(
            setup
                .transaction
                .send_response(success.clone())
                .await
                .is_err(),
            "first 2xx transport error is reported to the TU"
        );
        assert_eq!(
            setup.transaction.state(),
            TransactionState::Terminated,
            "first TU 2xx keeps the legacy Terminated projection"
        );
        assert!(
            setup.transaction.data.state.is_accepted(),
            "first TU 2xx enters private Accepted even when its transport write fails"
        );

        setup.mock_transport.fail_next_send();
        assert!(
            setup.transaction.send_response(success).await.is_err(),
            "repeated 2xx transport error is reported"
        );
        assert!(setup.transaction.data.state.is_accepted());

        tokio::time::advance(Duration::from_millis(3_200)).await;
        for _ in 0..8 {
            tokio::task::yield_now().await;
            if !setup.transaction.data.state.is_accepted() {
                break;
            }
        }
        assert_eq!(setup.transaction.state(), TransactionState::Terminated);
        assert!(!setup.transaction.data.state.is_accepted());
    }

    #[tokio::test(start_paused = true)]
    async fn explicit_shutdown_during_private_server_accepted_converges_immediately() {
        let setup = setup_test_environment().await;
        let original_request = (*setup.transaction.data.request).clone();
        setup
            .transaction
            .send_response(build_simple_response(StatusCode::Ok, &original_request))
            .await
            .expect("initial 2xx");
        assert!(setup.transaction.data.state.is_accepted());

        setup
            .transaction
            .data
            .cmd_tx
            .send(InternalTransactionCommand::Terminate)
            .await
            .expect("runner remains available");
        for _ in 0..8 {
            tokio::task::yield_now().await;
            if !setup.transaction.data.state.is_accepted()
                && setup.transaction.data.get_lifecycle()
                    == crate::transaction::state::TransactionLifecycle::Destroyed
            {
                break;
            }
        }

        assert!(!setup.transaction.data.state.is_accepted());
        assert!(setup.transaction.data.state.is_protocol_terminated());
        assert_eq!(
            setup.transaction.data.get_lifecycle(),
            crate::transaction::state::TransactionLifecycle::Destroyed
        );
    }

    #[tokio::test]
    async fn test_server_invite_ack_handling() {
        let mut setup = setup_test_environment().await;

        // Create and send a final error response
        let original_request = (*setup.transaction.data.request).clone();
        let final_response = build_simple_response(StatusCode::NotFound, &original_request);
        setup
            .transaction
            .send_response(final_response.clone())
            .await
            .expect("send_response failed");

        // Wait for state transition to Completed
        match TokioTimeout(Duration::from_millis(100), setup.tu_events_rx.recv()).await {
            Ok(Some(TransactionEvent::StateChanged { new_state, .. })) => {
                assert_eq!(new_state, TransactionState::Completed);
            }
            _ => panic!("Expected StateChanged event"),
        }

        // Create an ACK request
        let ack_request = SimpleRequestBuilder::new(Method::Ack, "sip:bob@target.com")
            .unwrap()
            .from("Alice", "sip:alice@atlanta.com", Some("fromtag"))
            .to("Bob", "sip:bob@target.com", None)
            .call_id("callid-invite-server-test")
            .cseq(1)
            .via(
                setup.transaction.remote_addr().to_string().as_str(),
                "UDP",
                Some(setup.transaction.id().branch.as_str()),
            )
            .build();

        // Send the ACK
        setup
            .transaction
            .process_request(ack_request.clone())
            .await
            .expect("process_request failed");

        // Check for AckReceived event
        match TokioTimeout(Duration::from_millis(100), setup.tu_events_rx.recv()).await {
            Ok(Some(TransactionEvent::AckReceived {
                transaction_id,
                request,
            })) => {
                assert_eq!(transaction_id, *setup.transaction.id());
                assert_eq!(request.method(), Method::Ack);
            }
            Ok(Some(other_event)) => panic!("Unexpected event: {:?}", other_event),
            _ => panic!("Expected AckReceived event"),
        }

        // Check for state transition to Confirmed
        match TokioTimeout(Duration::from_millis(100), setup.tu_events_rx.recv()).await {
            Ok(Some(TransactionEvent::StateChanged {
                transaction_id,
                previous_state,
                new_state,
            })) => {
                assert_eq!(transaction_id, *setup.transaction.id());
                assert_eq!(previous_state, TransactionState::Completed);
                assert_eq!(new_state, TransactionState::Confirmed);
            }
            Ok(Some(other_event)) => panic!("Unexpected event: {:?}", other_event),
            _ => panic!("Expected StateChanged event"),
        }

        // Check state
        assert_eq!(setup.transaction.state(), TransactionState::Confirmed);

        // Wait for Timer I to fire and transition to Terminated
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(setup.transaction.state(), TransactionState::Terminated);
    }

    #[tokio::test]
    async fn new_keeps_the_owned_request_instead_of_copying_it() {
        let mock_transport = Arc::new(UnitTestMockTransport::new("127.0.0.1:5090"));
        let (tu_events_tx, _tu_events_rx) = mpsc::channel(8);
        let request = SimpleRequestBuilder::new(Method::Invite, "sip:bob@target.com")
            .expect("Failed to create SimpleRequestBuilder")
            .from("Alice", "sip:alice@atlanta.com", Some("fromtag"))
            .to("Bob", "sip:bob@target.com", None)
            .call_id("callid-owned-request")
            .cseq(1)
            .via("127.0.0.1:5070", "UDP", Some("z9hG4bK.owned-request"))
            .build();
        let expected = request.clone();
        let header_buffer = request.headers.as_ptr();
        let tx_key = TransactionKey::from_request(&request).expect("transaction key");

        let transaction = ServerInviteTransaction::new(
            tx_key,
            request,
            SocketAddr::from_str("127.0.0.1:5070").unwrap(),
            mock_transport as Arc<dyn Transport>,
            tu_events_tx,
            None,
        )
        .expect("transaction");

        // A copy would own a newly allocated header list; the transaction
        // keeps the moved request and therefore the caller's buffer.
        assert_eq!(transaction.data().request.headers.as_ptr(), header_buffer);
        assert_eq!(*transaction.data().request, expected);
    }
}
