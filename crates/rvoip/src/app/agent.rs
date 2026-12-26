//! AI voice agents on a call.
//!
//! An agent either uses speech and dialog providers registered on the
//! orchestrator, or is hosted by Vapi. Both join the call as a participant of
//! their own, and leave through the same handle.

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use rvoip_core::commands::{AiAttachOptions, AttachmentRef};
use rvoip_core::harness::AiTerminalOutcome;
use rvoip_core::ids::{AiAttachmentId, ConnectionId};
#[cfg(feature = "vapi")]
use rvoip_vapi::{
    VapiAdapter, VapiAgentCall, VapiAgentOutcome, VapiCallOptions, VapiPeerFailurePolicy,
};
use tokio::sync::{oneshot, watch};

use super::call::{Call, CallId};
use super::{AppError, AppEventKind, AppResult, AppState};

/// How long taking an agent off a call may take before the app moves on.
const AGENT_END_TIMEOUT: Duration = Duration::from_secs(5);

/// An AI voice agent to connect callers to, for [`Call::connect_agent`].
#[derive(Clone)]
pub struct Agent(Kind);

#[derive(Clone)]
enum Kind {
    Providers(Box<AiAttachOptions>),
    #[cfg(feature = "vapi")]
    Vapi {
        adapter: Arc<VapiAdapter>,
        options: Box<VapiCallOptions>,
    },
}

impl fmt::Debug for Agent {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match &self.0 {
            Kind::Providers(_) => "Agent(providers)",
            #[cfg(feature = "vapi")]
            Kind::Vapi { .. } => "Agent(vapi)",
        })
    }
}

impl Agent {
    /// An agent built from your own models: the speech recognition, speech
    /// synthesis and dialog providers registered on
    /// [`RvoipApp::orchestrator`](super::RvoipApp::orchestrator) under the
    /// names in `options`.
    pub fn from_providers(options: AiAttachOptions) -> Self {
        Self(Kind::Providers(Box::new(options)))
    }

    /// An agent hosted by Vapi. Use one adapter for the whole app.
    ///
    /// The caller stays on the call when the agent leaves, whatever `options`
    /// says; the handler decides what happens next.
    #[cfg(feature = "vapi")]
    pub fn vapi(adapter: Arc<VapiAdapter>, options: VapiCallOptions) -> Self {
        Self(Kind::Vapi {
            adapter,
            options: Box::new(
                options.with_peer_failure_policy(VapiPeerFailurePolicy::LeaveCallerConnected),
            ),
        })
    }
}

/// Why an agent left a call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum AgentEndReason {
    /// The agent ended the conversation itself.
    AgentLeft,
    /// The agent or its provider failed or timed out. A handler can connect a
    /// person instead.
    Failed,
    /// The application took the agent off the call with
    /// [`ConnectedAgent::hang_up`], or connected a user.
    HungUp,
    /// The call ended, and the agent with it.
    CallEnded,
}

/// An AI agent on a call, from [`Call::connect_agent`].
///
/// Cloning gives another handle to the same agent.
#[derive(Clone)]
pub struct ConnectedAgent {
    inner: Arc<AgentInner>,
}

struct AgentInner {
    app: Arc<AppState>,
    signal: Arc<AgentSignal>,
    route: Route,
}

enum Route {
    Providers(AiAttachmentId),
    #[cfg(feature = "vapi")]
    Vapi(Arc<VapiAgentCall>),
}

impl fmt::Debug for ConnectedAgent {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ConnectedAgent")
            .field("end_reason", &self.inner.signal.end_reason())
            .finish_non_exhaustive()
    }
}

/// Why the agent left, once it has. The app's event loop sets it and never
/// waits.
pub(super) struct AgentSignal {
    caller: ConnectionId,
    ended: watch::Sender<Option<AgentEndReason>>,
    /// The call, once the agent is on it. Its end is reported from then on.
    established: OnceLock<CallId>,
    /// `AgentLeft` has been emitted.
    left_reported: AtomicBool,
}

impl AgentSignal {
    fn new(caller: ConnectionId) -> Arc<Self> {
        Arc::new(Self {
            caller,
            ended: watch::Sender::new(None),
            established: OnceLock::new(),
            left_reported: AtomicBool::new(false),
        })
    }

    fn end_reason(&self) -> Option<AgentEndReason> {
        *self.ended.borrow()
    }

    /// The first reason wins; returns whether this one did.
    fn end(&self, app: &AppState, reason: AgentEndReason) -> bool {
        let first = self.ended.send_if_modified(|ended| {
            if ended.is_some() {
                return false;
            }
            *ended = Some(reason);
            true
        });
        if first {
            self.report_left(app);
        }
        first
    }

    fn established(&self, app: &AppState, call_id: CallId) {
        let _ = self.established.set(call_id);
        app.emit(call_id, AppEventKind::AgentConnected);
        self.report_left(app);
    }

    /// Emit `AgentLeft` once, for an agent that was connected and has left.
    fn report_left(&self, app: &AppState) {
        let (Some(call_id), Some(reason)) = (self.established.get(), self.end_reason()) else {
            return;
        };
        if !self.left_reported.swap(true, Ordering::AcqRel) {
            app.emit(*call_id, AppEventKind::AgentLeft { reason });
        }
    }

    /// The agent stopped by itself, unless the caller went first.
    fn stopped(&self, app: &AppState, reason: AgentEndReason) {
        // The adapter forgets a caller before core hears of the hangup, and the
        // agent may lose its audio in between.
        let caller_is_gone = app
            .orchestrator
            .connection_transport(&self.caller)
            .and_then(|transport| app.orchestrator.adapter(transport))
            .map_or(true, |adapter| !adapter.is_connection_live(&self.caller))
            || app
                .calls
                .by_connection(&self.caller)
                .is_none_or(|call| call.is_over());
        self.end(
            app,
            if caller_is_gone {
                AgentEndReason::CallEnded
            } else {
                reason
            },
        );
    }

    async fn ended(&self) -> AgentEndReason {
        let mut ended = self.ended.subscribe();
        loop {
            if let Some(reason) = *ended.borrow_and_update() {
                return reason;
            }
            // `self` owns the sender.
            if ended.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
        }
    }
}

/// Core says how an agent built from providers ended.
pub(super) fn terminated(app: &AppState, id: &AiAttachmentId, outcome: AiTerminalOutcome) {
    if let Some((_, signal)) = app.agents.remove(id) {
        signal.stopped(
            app,
            match outcome {
                AiTerminalOutcome::Ended => AgentEndReason::AgentLeft,
                AiTerminalOutcome::Cancelled => AgentEndReason::HungUp,
                _ => AgentEndReason::Failed,
            },
        );
    }
}

/// Look for agents that ended without the app hearing of it, because core's
/// event broadcast overtook it.
pub(super) fn find_ended(app: &AppState) {
    let ended: Vec<_> = app
        .agents
        .iter()
        .map(|entry| entry.key().clone())
        .filter(|id| !is_attached(app, id))
        .collect();
    for id in ended {
        // How it ended is lost.
        terminated(app, &id, AiTerminalOutcome::Ended);
    }
}

/// Every agent on a call is a participant of its Session while it is attached.
fn is_attached(app: &AppState, id: &AiAttachmentId) -> bool {
    app.orchestrator.ai_attachment_participant(id).is_some()
}

/// Put `agent` on the call.
async fn join(call: &Call, agent: Agent) -> AppResult<ConnectedAgent> {
    let app = Arc::clone(call.app());
    let caller = call.connection_id().clone();
    let signal = AgentSignal::new(caller.clone());
    let route = match agent.0 {
        Kind::Providers(options) => {
            let id = app.orchestrator.attach_ai(caller, *options).await?;
            app.agents.insert(id.clone(), Arc::clone(&signal));
            // It may have ended before the app knew its id.
            if !is_attached(&app, &id) {
                terminated(&app, &id, AiTerminalOutcome::Ended);
            }
            Route::Providers(id)
        }
        #[cfg(feature = "vapi")]
        Kind::Vapi { adapter, options } => {
            let vapi = adapter
                .attach_agent(&app.orchestrator, caller, *options)
                .await?;
            let vapi = Arc::new(vapi);
            let (watched, watcher, watching) =
                (Arc::clone(&vapi), Arc::clone(&signal), Arc::clone(&app));
            tokio::spawn(async move {
                let reason = match watched.wait_shared().await {
                    VapiAgentOutcome::AgentFailed(_) => AgentEndReason::Failed,
                    VapiAgentOutcome::HandedOff => AgentEndReason::HungUp,
                    VapiAgentOutcome::CallerEnded | VapiAgentOutcome::EventStreamClosed => {
                        AgentEndReason::CallEnded
                    }
                    _ => AgentEndReason::AgentLeft,
                };
                watcher.stopped(&watching, reason);
            });
            Route::Vapi(vapi)
        }
    };
    Ok(ConnectedAgent {
        inner: Arc::new(AgentInner { app, signal, route }),
    })
}

impl ConnectedAgent {
    /// Whether the agent has left.
    pub fn is_ended(&self) -> bool {
        self.inner.signal.end_reason().is_some()
    }

    /// Wait until the agent leaves the call, and say why.
    pub async fn ended(&self) -> AgentEndReason {
        self.inner.signal.ended().await
    }

    /// Take the agent off the call. The caller stays. Succeeds if the agent
    /// has already left.
    pub async fn hang_up(&self) -> AppResult<()> {
        self.end(AgentEndReason::HungUp).await;
        Ok(())
    }

    /// The Vapi call, for example to make the agent say something. `None` for
    /// an agent built from providers.
    #[cfg(feature = "vapi")]
    pub fn vapi_call(&self) -> Option<&VapiAgentCall> {
        match &self.inner.route {
            Route::Vapi(call) => Some(call),
            Route::Providers(_) => None,
        }
    }

    pub(super) async fn end(&self, reason: AgentEndReason) {
        if self.inner.signal.end(&self.inner.app, reason) {
            self.release().await;
        }
    }

    async fn release(&self) {
        let inner = &self.inner;
        let orchestrator = &inner.app.orchestrator;
        let released = tokio::time::timeout(AGENT_END_TIMEOUT, async {
            match &inner.route {
                Route::Providers(id) => {
                    inner.app.agents.remove(id);
                    orchestrator.detach(AttachmentRef::Ai(id.clone())).await
                }
                #[cfg(feature = "vapi")]
                Route::Vapi(call) => {
                    // First, so that the caller can be bridged to someone else
                    // at once.
                    let _ = orchestrator
                        .unbridge_connections(call.bridge_id().clone())
                        .await;
                    call.end().await
                }
            }
        })
        .await;
        match released {
            Ok(Ok(())) => {}
            // Normal when the agent was leaving anyway.
            Ok(Err(error)) => {
                tracing::debug!(caller = %inner.signal.caller, %error, "agent was not taken off");
            }
            Err(_) => {
                tracing::warn!(caller = %inner.signal.caller, "taking an agent off a call timed out");
            }
        }
    }
}

/// An agent on its way to the code that asked for it. If that code is gone,
/// the agent leaves.
struct Joined(Option<ConnectedAgent>);

impl Drop for Joined {
    fn drop(&mut self) {
        if let (Some(agent), Ok(runtime)) = (self.0.take(), tokio::runtime::Handle::try_current()) {
            runtime.spawn(async move { agent.end(AgentEndReason::HungUp).await });
        }
    }
}

impl Call {
    /// Connect the caller to an AI agent.
    ///
    /// The caller stays on the call when the agent leaves;
    /// [`ConnectedAgent::ended`] says so. To hand the caller to a person, use
    /// [`Call::connect_user`] while the agent is on the call: the agent keeps
    /// talking until the user answers, and then leaves.
    ///
    /// A call has one agent at a time, and none while a user is connected;
    /// otherwise this returns [`AppError::Policy`].
    ///
    /// ```rust,no_run
    /// use rvoip::app::{Agent, AgentEndReason, AppResult, Call};
    ///
    /// async fn answer(call: Call, agent: Agent) -> AppResult<()> {
    ///     let agent = call.connect_agent(agent).await?;
    ///     if agent.ended().await == AgentEndReason::Failed {
    ///         call.connect_user("alice").await?.ended().await;
    ///     }
    ///     Ok(())
    /// }
    /// ```
    pub async fn connect_agent(&self, agent: Agent) -> AppResult<ConnectedAgent> {
        self.ensure_live()?;
        let leg = self.leg().lock().await;
        if leg.as_ref().is_some_and(|leg| !leg.is_ended()) {
            return Err(AppError::Policy(
                "the call is already connected to a user".into(),
            ));
        }
        let mut current = self.agent().lock().await;
        self.ensure_live()?;
        if current.as_ref().is_some_and(|agent| !agent.is_ended()) {
            return Err(AppError::Policy("the call already has an agent".into()));
        }
        // In a task, so that giving up here cannot leave half an agent, which
        // a provider may bill for.
        let (reply, joined) = oneshot::channel();
        let call = self.clone();
        tokio::spawn(async move {
            let joined = join(&call, agent).await;
            let _ = reply.send(joined.map(|agent| Joined(Some(agent))));
        });
        let mut joined = tokio::select! {
            joined = joined => joined.unwrap_or(Err(AppError::CallEnded))?,
            _ = self.ended() => return Err(AppError::CallEnded),
        };
        let agent = joined.0.take().ok_or(AppError::CallEnded)?;
        *current = Some(agent.clone());
        agent.inner.signal.established(self.app(), *self.id());
        Ok(agent)
    }

    /// Take the agent, if there is one, off the call.
    pub(super) async fn end_agent(&self, reason: AgentEndReason) {
        if let Some(agent) = self.agent().lock().await.take() {
            agent.end(reason).await;
        }
    }
}
