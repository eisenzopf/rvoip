//! Orchestrator-backed fulfillment for UCTP conversation envelopes.
//!
//! Substrate adapters call [`consume_conversation_event`] from their
//! coordinator event loop so `conversation.create` / `list` / `close`
//! oneshots are never dropped.
//!
//! Conversation operations are scoped to the peer that created them. A
//! Conversation opened by `conversation.create` belongs to the authenticated
//! principal that sent it (its issuer, tenant and subject), and is stamped
//! with that principal's tenant. `conversation.list` returns only the peer's
//! own Conversations, and `conversation.close`, or a `conversation.create`
//! naming an existing `cid`, works only on them; any other Conversation
//! answers `error 404 not-found`. An application can widen this to every
//! Conversation opened by its tenant with [`set_conversation_visibility`].
//! Conversations the application opens itself through the [`Orchestrator`]
//! belong to no peer.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use chrono::Utc;
use rvoip_auth_core::{AuthenticatedPrincipal, PrincipalOwnershipKey};
use rvoip_core::adapter::EndReason;
use rvoip_core::conversation::{ConversationPolicy as CorePolicy, ConversationState};
use rvoip_core::ids::{ConversationId, TenantId};
use rvoip_core::participant::ParticipantKind;
use rvoip_core::Orchestrator;

use crate::errors::UctpError;
use crate::payloads::conversation::{
    ConversationPolicy, InitialParticipant, Participant as WireParticipant,
};
use crate::state::events::{
    ConversationClosedReply, ConversationListReply, ConversationOpenedReply, UctpSessionEvent,
};

/// How long a peer's `conversation.close` waits for each call to hang up. Less
/// than [`SIGNALING_SEND_TIMEOUT`](crate::state::SIGNALING_SEND_TIMEOUT), after
/// which the peer gets an error instead of the reply.
const CLOSE_HANG_UP_LIMIT: Duration = Duration::from_secs(3);

/// Reason sent with `error 404 not-found` for a Conversation the peer cannot
/// reach.
const UNKNOWN_CID: &str = "unknown-cid";

/// Which Conversations a peer's conversation operations reach.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[non_exhaustive]
pub enum ConversationVisibility {
    /// Only the Conversations the peer's own principal created. The default.
    #[default]
    Creator,
    /// Also the Conversations created by any principal of the same issuer and
    /// tenant. Principals without a tenant still reach only their own.
    Tenant,
}

/// The peer a conversation command comes from.
#[derive(Clone, Copy, Debug)]
pub struct ConversationRequester<'a> {
    principal: Option<&'a AuthenticatedPrincipal>,
    app_chosen_cid: bool,
}

impl<'a> ConversationRequester<'a> {
    /// The peer authenticated as `principal`. With `None`, every command is
    /// answered `not-found`.
    pub fn new(principal: Option<&'a AuthenticatedPrincipal>) -> Self {
        Self {
            principal,
            app_chosen_cid: false,
        }
    }

    /// The `cid` of a `conversation.create` was chosen by the application
    /// (for example by a create hook), not by the peer. The peer may then join
    /// that Conversation even if it belongs to no peer or to another one.
    pub fn with_app_chosen_cid(mut self) -> Self {
        self.app_chosen_cid = true;
        self
    }
}

/// Choose which Conversations the peers of `orchestrator` reach. Applies to
/// every UCTP adapter bound to it, from their next command on.
pub fn set_conversation_visibility(
    orchestrator: &Arc<Orchestrator>,
    visibility: ConversationVisibility,
) {
    let owners = owners(orchestrator);
    lock(&owners).visibility = visibility;
}

/// The owners of one Orchestrator's peer-created Conversations.
#[derive(Default)]
struct Owners {
    by_cid: HashMap<ConversationId, PrincipalOwnershipKey>,
    visibility: ConversationVisibility,
    /// Size at which entries for Conversations no longer open are dropped.
    prune_at: usize,
}

impl Owners {
    fn reaches(&self, owner: &PrincipalOwnershipKey, peer: &PrincipalOwnershipKey) -> bool {
        owner == peer
            || (self.visibility == ConversationVisibility::Tenant
                && peer.tenant.is_some()
                && owner.tenant == peer.tenant
                && owner.issuer == peer.issuer)
    }

    fn prune(&mut self, orch: &Orchestrator) {
        if self.by_cid.len() < self.prune_at {
            return;
        }
        self.by_cid.retain(|id, _| is_open(orch, id));
        self.prune_at = (self.by_cid.len() * 2).max(64);
    }
}

type OwnerTable = Arc<Mutex<Owners>>;

/// One owner table per live Orchestrator, shared by all its adapters.
fn owners(orch: &Arc<Orchestrator>) -> OwnerTable {
    static TABLES: OnceLock<Mutex<Vec<(Weak<Orchestrator>, OwnerTable)>>> = OnceLock::new();
    let mut tables = TABLES
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    tables.retain(|(core, _)| core.strong_count() > 0);
    let target = Arc::downgrade(orch);
    if let Some((_, table)) = tables.iter().find(|(core, _)| core.ptr_eq(&target)) {
        return Arc::clone(table);
    }
    let table = OwnerTable::default();
    tables.push((target, Arc::clone(&table)));
    table
}

fn lock(table: &OwnerTable) -> std::sync::MutexGuard<'_, Owners> {
    table
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn is_open(orch: &Orchestrator, id: &ConversationId) -> bool {
    orch.conversation(id)
        .and_then(|handle| {
            handle
                .read()
                .ok()
                .map(|conv| conv.state == ConversationState::Open)
        })
        .unwrap_or(false)
}

/// Whether `event` is a command [`consume_conversation_event`] fulfills.
/// Lets an adapter look up the peer's principal only for those.
pub fn is_conversation_command(event: &UctpSessionEvent) -> bool {
    matches!(
        event,
        UctpSessionEvent::ConversationCreate { .. }
            | UctpSessionEvent::ConversationList { .. }
            | UctpSessionEvent::ConversationClose { .. }
    )
}

/// If `event` is a conversation command, fulfill it against `orchestrator`
/// on behalf of `requester` and return `None`. Otherwise return the event for
/// the adapter to map.
///
/// `conversation.close` is fulfilled in its own task, because it hangs up the
/// Conversation's calls; the others are answered before this returns.
pub async fn consume_conversation_event(
    orchestrator: Option<&Arc<Orchestrator>>,
    requester: ConversationRequester<'_>,
    event: UctpSessionEvent,
) -> Option<UctpSessionEvent> {
    let peer = requester.principal;
    match event {
        UctpSessionEvent::ConversationCreate {
            cid,
            tenant_id,
            policy,
            idle_close_secs,
            metadata,
            initial_participants,
            reply,
            ..
        } => {
            let _ = reply.send(
                fulfill_conversation_create(
                    orchestrator,
                    requester,
                    cid,
                    tenant_id,
                    policy,
                    idle_close_secs,
                    metadata,
                    initial_participants,
                )
                .await,
            );
            None
        }
        UctpSessionEvent::ConversationList {
            filter,
            limit,
            reply,
            ..
        } => {
            let _ = reply.send(fulfill_conversation_list(orchestrator, peer, filter, limit).await);
            None
        }
        UctpSessionEvent::ConversationClose {
            cid,
            reason_code,
            reason,
            reply,
            ..
        } => {
            // Closing hangs up the Conversation's calls, which can take a
            // while. Run it aside so the peer's other events keep flowing.
            // The peer's signaling waits for this reply before its next
            // command, so it has one close running at a time.
            let orchestrator = orchestrator.cloned();
            let peer = peer.map(AuthenticatedPrincipal::ownership_key);
            tokio::spawn(async move {
                let closed = fulfill_conversation_close(
                    orchestrator.as_ref(),
                    peer,
                    cid,
                    reason_code,
                    reason,
                )
                .await;
                let _ = reply.send(closed);
            });
            None
        }
        other => Some(other),
    }
}

#[allow(clippy::too_many_arguments)]
async fn fulfill_conversation_create(
    orchestrator: Option<&Arc<Orchestrator>>,
    requester: ConversationRequester<'_>,
    cid: Option<String>,
    tenant_id: String,
    policy: ConversationPolicy,
    idle_close_secs: Option<u32>,
    metadata: serde_json::Value,
    _initial_participants: Vec<InitialParticipant>,
) -> Result<ConversationOpenedReply, UctpError> {
    let orch = orchestrator.ok_or(UctpError::Closed)?;
    let principal = requester
        .principal
        .ok_or(UctpError::NotFound(UNKNOWN_CID))?;
    // The Conversation takes the peer's own tenant. A peer without one keeps
    // the earlier behaviour: its requested tenant, or a fresh one.
    let tenant = match principal.tenant.as_deref() {
        Some(own) if tenant_id.is_empty() || tenant_id == own => {
            TenantId::from_string(own.to_owned())
        }
        Some(_) => return Err(UctpError::Forbidden("tenant-mismatch")),
        None if tenant_id.is_empty() => TenantId::new(),
        None => TenantId::from_string(tenant_id),
    };
    let core_policy = match policy {
        ConversationPolicy::Persistent => CorePolicy::Persistent,
        ConversationPolicy::Ephemeral => CorePolicy::Ephemeral {
            idle_close_secs: u64::from(idle_close_secs.unwrap_or(30)),
        },
    };
    let meta = metadata_to_map(&metadata);
    let peer = principal.ownership_key();
    let table = owners(orch);
    let id = match cid.filter(|cid| !cid.is_empty()) {
        Some(cid) => ConversationId::from_string(cid),
        None => ConversationId::new(),
    };
    // Decide under the lock, and reserve a new id before opening it, so two
    // peers naming the same new `cid` cannot both own it.
    let reserved = {
        let mut owners = lock(&table);
        owners.prune(orch);
        let open = is_open(orch, &id);
        match owners.by_cid.get(&id) {
            Some(owner) if open => {
                if !owners.reaches(owner, &peer) {
                    return Err(UctpError::NotFound(UNKNOWN_CID));
                }
                false
            }
            _ if open => {
                // Opened by the application, not by a peer.
                if !requester.app_chosen_cid {
                    return Err(UctpError::NotFound(UNKNOWN_CID));
                }
                false
            }
            _ => {
                owners.by_cid.insert(id.clone(), peer.clone());
                true
            }
        }
    };
    let opened = orch
        .open_conversation_with_id(id.clone(), tenant, core_policy, meta)
        .await;
    let conversation_id = match opened {
        Ok(conversation_id) => conversation_id,
        Err(_) => {
            if reserved {
                let mut owners = lock(&table);
                if owners.by_cid.get(&id) == Some(&peer) {
                    owners.by_cid.remove(&id);
                }
            }
            return Err(UctpError::Closed);
        }
    };
    snapshot_opened(orch, &conversation_id, policy, idle_close_secs, metadata)
}

async fn fulfill_conversation_list(
    orchestrator: Option<&Arc<Orchestrator>>,
    principal: Option<&AuthenticatedPrincipal>,
    filter: serde_json::Value,
    limit: Option<u32>,
) -> Result<ConversationListReply, UctpError> {
    let orch = orchestrator.ok_or(UctpError::Closed)?;
    let Some(principal) = principal else {
        return Ok(ConversationListReply {
            conversations: Vec::new(),
            next_cursor: None,
        });
    };
    let peer = principal.ownership_key();
    let tenant_filter = filter
        .get("tenant_id")
        .and_then(|value| value.as_str())
        .map(ToOwned::to_owned);
    let limit = limit.unwrap_or(50) as usize;
    let table = owners(orch);
    let reachable: Vec<ConversationId> = {
        let owners = lock(&table);
        orch.live_conversation_ids()
            .into_iter()
            .filter(|id| {
                owners
                    .by_cid
                    .get(id)
                    .is_some_and(|owner| owners.reaches(owner, &peer))
            })
            .collect()
    };
    let mut conversations = Vec::new();
    for id in reachable {
        if conversations.len() >= limit {
            break;
        }
        let Some(handle) = orch.conversation(&id) else {
            continue;
        };
        let conv = handle.read().map_err(|_| UctpError::Closed)?;
        if conv.state != ConversationState::Open {
            continue;
        }
        if let Some(tenant_id) = tenant_filter.as_ref() {
            if conv.tenant_id.as_str() != tenant_id {
                continue;
            }
        }
        let policy = match &conv.policy {
            CorePolicy::Persistent => ConversationPolicy::Persistent,
            CorePolicy::Ephemeral { .. } => ConversationPolicy::Ephemeral,
        };
        let idle_close_secs = match &conv.policy {
            CorePolicy::Ephemeral { idle_close_secs } => u32::try_from(*idle_close_secs).ok(),
            CorePolicy::Persistent => None,
        };
        drop(conv);
        conversations.push(snapshot_opened(
            orch,
            &id,
            policy,
            idle_close_secs,
            serde_json::Value::Null,
        )?);
    }
    Ok(ConversationListReply {
        conversations,
        next_cursor: None,
    })
}

async fn fulfill_conversation_close(
    orchestrator: Option<&Arc<Orchestrator>>,
    peer: Option<PrincipalOwnershipKey>,
    cid: Option<String>,
    reason_code: Option<u16>,
    reason: Option<String>,
) -> Result<ConversationClosedReply, UctpError> {
    let orch = orchestrator.ok_or(UctpError::Closed)?;
    let cid = cid.ok_or(UctpError::MissingField("cid"))?;
    let peer = peer.ok_or(UctpError::NotFound(UNKNOWN_CID))?;
    let id = ConversationId::from_string(cid.clone());
    let table = owners(orch);
    {
        let owners = lock(&table);
        let reachable = owners
            .by_cid
            .get(&id)
            .is_some_and(|owner| owners.reaches(owner, &peer));
        if !reachable || !is_open(orch, &id) {
            return Err(UctpError::NotFound(UNKNOWN_CID));
        }
    }
    hang_up_sessions(orch, &id).await;
    orch.close_conversation(id.clone(), true)
        .await
        .map_err(|_| UctpError::Closed)?;
    lock(&table).by_cid.remove(&id);
    Ok(ConversationClosedReply {
        cid,
        reason_code: reason_code.unwrap_or(200),
        reason: reason.unwrap_or_else(|| "explicit-close".into()),
        closed_at: Utc::now(),
    })
}

/// End the Conversation's live Sessions, all at once, quickly enough for the
/// close to be answered before the peer is told it timed out.
async fn hang_up_sessions(orch: &Arc<Orchestrator>, id: &ConversationId) {
    let sessions: Vec<_> = match orch.conversation(id) {
        Some(handle) => match handle.read() {
            Ok(conversation) => conversation.sessions.iter().cloned().collect(),
            Err(_) => return,
        },
        None => return,
    };
    let limit = orch.config.session_end_timeout.min(CLOSE_HANG_UP_LIMIT);
    let mut ending = tokio::task::JoinSet::new();
    for session_id in sessions {
        let orch = Arc::clone(orch);
        ending.spawn(async move {
            // Already ended, or not there: nothing to hang up.
            let _ = orch
                .end_session_bounded(session_id, EndReason::Normal, limit)
                .await;
        });
    }
    while ending.join_next().await.is_some() {}
}

fn snapshot_opened(
    orch: &Orchestrator,
    conversation_id: &ConversationId,
    policy: ConversationPolicy,
    idle_close_secs: Option<u32>,
    metadata: serde_json::Value,
) -> Result<ConversationOpenedReply, UctpError> {
    let handle = orch
        .conversation(conversation_id)
        .ok_or(UctpError::Closed)?;
    let conv = handle.read().map_err(|_| UctpError::Closed)?;
    let participants = conv
        .participants
        .iter()
        .map(|participant| WireParticipant {
            participant_id: participant.id.to_string(),
            identity_id: participant
                .identity_ref
                .as_ref()
                .map(ToString::to_string)
                .unwrap_or_default(),
            kind: match participant.kind {
                ParticipantKind::Human => "human".into(),
                ParticipantKind::Ai => "ai".into(),
                ParticipantKind::System => "system".into(),
                ParticipantKind::External => "external".into(),
            },
            role: format!("{:?}", participant.role).to_lowercase(),
            display_name: participant.display_name.clone(),
        })
        .collect();
    Ok(ConversationOpenedReply {
        cid: conversation_id.to_string(),
        tenant_id: conv.tenant_id.to_string(),
        policy,
        idle_close_secs,
        participants,
        opened_at: conv.opened_at,
        metadata,
    })
}

fn metadata_to_map(value: &serde_json::Value) -> HashMap<String, String> {
    match value {
        serde_json::Value::Object(map) => map
            .iter()
            .filter_map(|(key, value)| value.as_str().map(|text| (key.clone(), text.to_owned())))
            .collect(),
        _ => HashMap::new(),
    }
}
