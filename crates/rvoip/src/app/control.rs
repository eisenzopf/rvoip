//! What an application can do to a caller mid-call: hold, keypresses,
//! transfer and recording.

use std::collections::VecDeque;
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use rvoip_core::adapter::{TransferAttemptId, TransferStatus, TransferTarget};
use rvoip_core::commands::RecordingTarget;
use rvoip_core::harness::RecordingArtifact;
use rvoip_core::ids::{ConnectionId, RecordingId};
use tokio::sync::{oneshot, Notify};

use super::call::Call;
use super::{AppError, AppResult, AppState};

/// How long each key sent by [`Call::send_dtmf`] sounds.
const KEY_DURATION: Duration = Duration::from_millis(160);
/// Unread keypresses kept for a call. A person cannot press this many before
/// a handler reads them, so more is a fault or an attack.
const MAX_UNREAD_KEYS: usize = 256;

/// How a transfer ended, from [`Call::transfer`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum TransferOutcome {
    /// The caller reached the target.
    Completed,
    /// The caller left before their phone reported a result. Many phones hang
    /// up as soon as a transfer succeeds, but a caller who gave up looks the
    /// same.
    CallerLeft,
}

/// The state the controls of one call keep. The dispatcher writes it and never
/// waits.
#[derive(Default)]
pub(super) struct Controls {
    keys: Mutex<VecDeque<char>>,
    new_key: Notify,
    transfer: Mutex<Option<PendingTransfer>>,
}

struct PendingTransfer {
    attempt: TransferAttemptId,
    result: oneshot::Sender<Result<(), u16>>,
}

impl Controls {
    pub(super) fn keys_pressed(&self, digits: &str) {
        let mut keys = self.keys.lock().unwrap_or_else(PoisonError::into_inner);
        let room = MAX_UNREAD_KEYS - keys.len();
        keys.extend(digits.chars().take(room));
        drop(keys);
        self.new_key.notify_one();
    }

    pub(super) fn transfer_status(
        &self,
        attempt: Option<&TransferAttemptId>,
        status: &TransferStatus,
    ) {
        let result = match status {
            TransferStatus::Completed { .. } => Ok(()),
            TransferStatus::Failed { status_code, .. } => Err(*status_code),
            _ => return,
        };
        let mut pending = self.transfer.lock().unwrap_or_else(PoisonError::into_inner);
        // Adapters that cannot correlate report no attempt.
        if pending
            .as_ref()
            .is_some_and(|pending| attempt.is_none_or(|attempt| *attempt == pending.attempt))
        {
            if let Some(pending) = pending.take() {
                let _ = pending.result.send(result);
            }
        }
    }
}

/// Forgets a transfer whose future was dropped, unless a newer one took over.
struct ForgetTransfer<'a> {
    controls: &'a Controls,
    attempt: TransferAttemptId,
}

impl Drop for ForgetTransfer<'_> {
    fn drop(&mut self) {
        let mut pending = self
            .controls
            .transfer
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if pending
            .as_ref()
            .is_some_and(|pending| pending.attempt == self.attempt)
        {
            *pending = None;
        }
    }
}

impl Call {
    /// Put the caller on hold.
    ///
    /// This holds the caller's connection only. A user on the call is not put
    /// on hold.
    pub async fn hold(&self) -> AppResult<()> {
        self.ensure_live()?;
        self.app()
            .orchestrator
            .hold(self.connection_id().clone())
            .await?;
        Ok(())
    }

    /// Take the caller off hold.
    pub async fn resume(&self) -> AppResult<()> {
        self.ensure_live()?;
        self.app()
            .orchestrator
            .resume(self.connection_id().clone())
            .await?;
        Ok(())
    }

    /// Send keypresses to the caller: `0` to `9`, `*`, `#` and `A` to `D`.
    pub async fn send_dtmf(&self, keys: &str) -> AppResult<()> {
        self.ensure_live()?;
        self.app()
            .orchestrator
            .send_dtmf(
                self.connection_id().clone(),
                keys,
                KEY_DURATION.as_millis() as u32,
            )
            .await?;
        Ok(())
    }

    /// The next key the caller pressed, oldest first. Waits until there is one.
    ///
    /// Returns `None` once the call is over and the keys pressed before the
    /// hangup have been read. Each key is returned once, also when several
    /// handles to the call are reading. Dropping the future loses nothing, so
    /// it can be used in `tokio::select!`. Up to 256 unread keys are kept.
    pub async fn next_key(&self) -> Option<char> {
        let controls = self.controls();
        loop {
            let new_key = controls.new_key.notified();
            // Read before the keys: a hangup is announced after them.
            let over = self.is_over();
            {
                let mut keys = controls.keys.lock().unwrap_or_else(PoisonError::into_inner);
                if let Some(key) = keys.pop_front() {
                    if !keys.is_empty() {
                        // For another reader that is waiting.
                        controls.new_key.notify_one();
                    }
                    return Some(key);
                }
            }
            if over {
                return None;
            }
            tokio::select! {
                () = new_key => {}
                _ = self.ended() => {}
            }
        }
    }

    /// Ask the caller's phone to call `target`, a SIP URI, instead (a blind
    /// transfer), and wait for the result.
    ///
    /// On success the caller has left for the target, so the handler can
    /// return. When the target does not take the call this returns
    /// [`AppError::TransferFailed`], and the caller is still here.
    ///
    /// A phone may never report a result. Use `tokio::time::timeout` to stop
    /// waiting; that does not cancel the transfer. A SIP call can be
    /// transferred once: a second attempt returns an error. WebRTC callers
    /// cannot be transferred.
    pub async fn transfer(&self, target: impl Into<String>) -> AppResult<TransferOutcome> {
        self.ensure_live()?;
        let controls = self.controls();
        let attempt = TransferAttemptId::new();
        let (result, reported) = oneshot::channel();
        {
            let mut pending = controls
                .transfer
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if pending.is_some() {
                return Err(AppError::Policy(
                    "the caller is already being transferred".into(),
                ));
            }
            // Set first: the result can arrive before the request returns.
            *pending = Some(PendingTransfer {
                attempt: attempt.clone(),
                result,
            });
        }
        let _forget = ForgetTransfer {
            controls,
            attempt: attempt.clone(),
        };
        self.app()
            .orchestrator
            .transfer_connection_with_attempt(
                self.connection_id().clone(),
                attempt,
                TransferTarget::Uri(target.into()),
            )
            .await?;
        tokio::select! {
            // First, because a hangup is announced after the result.
            biased;
            Ok(result) = reported => match result {
                Ok(()) => Ok(TransferOutcome::Completed),
                Err(status_code) => Err(AppError::TransferFailed { status_code }),
            },
            _ = self.ended() => Ok(TransferOutcome::CallerLeft),
        }
    }

    /// Record the call into the recording sink registered as `sink`.
    ///
    /// Register it first, with `register_recording_sink` or
    /// `register_recording_sink_factory` on
    /// [`RvoipApp::orchestrator`](super::RvoipApp::orchestrator). A factory
    /// gives each call a sink of its own; a plain sink is shared.
    ///
    /// The recording covers the caller and anyone rung for the call, also when
    /// they join later. It does not cover a user reached through a connection
    /// they already had open. It stops with the call.
    pub async fn start_recording(&self, sink: &str) -> AppResult<CallRecording> {
        self.ensure_live()?;
        let app = Arc::clone(self.app());
        let id = app
            .orchestrator
            .start_recording(RecordingTarget::Session(self.session_id().clone()), sink)
            .await?;
        Ok(CallRecording { id, app })
    }
}

/// A recording of a call, from [`Call::start_recording`].
///
/// Dropping it does not stop the recording.
#[derive(Clone)]
pub struct CallRecording {
    id: RecordingId,
    app: Arc<AppState>,
}

impl fmt::Debug for CallRecording {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CallRecording")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl CallRecording {
    /// Core's identifier for the recording.
    pub fn id(&self) -> &RecordingId {
        &self.id
    }

    /// Leave out what is said from now on, for example a card number.
    pub async fn pause(&self) -> AppResult<()> {
        self.app
            .orchestrator
            .pause_recording(self.id.clone())
            .await?;
        Ok(())
    }

    /// Record again after [`Self::pause`].
    pub async fn resume(&self) -> AppResult<()> {
        self.app
            .orchestrator
            .resume_recording(self.id.clone())
            .await?;
        Ok(())
    }

    /// Stop, and say where the recording was written. Returns an error when it
    /// has already stopped, also when the call ended.
    pub async fn stop(self) -> AppResult<RecordingArtifact> {
        Ok(self.app.orchestrator.stop_recording(self.id).await?)
    }
}

/// Tell the call on `connection_id` what `apply` says, if there is one.
pub(super) fn signal(app: &AppState, connection_id: &ConnectionId, apply: impl Fn(&Controls)) {
    if let Some(call) = app.calls.by_connection(connection_id) {
        apply(call.controls());
    }
}
