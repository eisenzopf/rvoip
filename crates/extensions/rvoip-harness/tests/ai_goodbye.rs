//! An `attach_ai` agent on an in-process call says goodbye and hangs up its
//! own call. A colleague in the same Session stays connected.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use rvoip_core::adapter::{ConnectionAdapter, OriginateRequest};
use rvoip_core::capability::CapabilityDescriptor;
use rvoip_core::commands::AiAttachOptions;
use rvoip_core::connection::{Direction, Transport};
use rvoip_core::conversation::ConversationPolicy;
use rvoip_core::error::Result;
use rvoip_core::events::{AiTerminalOutcome, Event};
use rvoip_core::ids::{AiSessionId, ConnectionId, ParticipantId, SessionId, StreamId, TenantId};
use rvoip_core::session::{SessionMedium, SessionState};
use rvoip_core::stream::{MediaFrame, StreamKind};
use rvoip_core::{Config, Orchestrator};
use rvoip_harness::{
    AiOriginateContext, AsrConfig, AsrProvider, AsrResult, AsrStream, DialogAction, DialogContext,
    DialogProvider, DialogSession, InProcessAiAdapter, InProcessAiConfig, InProcessAiMedia,
    InProcessAiSession, InProcessAiSessionFactory, InProcessAiSessionLifecycle,
    InProcessAiSessionRequest, Speech, TtsAudioFormat, TtsPlayback, TtsProvider, TtsRequest,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const DEADLINE: Duration = Duration::from_secs(5);
/// Frames in the goodbye.
const FRAMES: usize = 3;

/// Someone on an in-process line. Reports when the line is up, and each
/// frame they hear.
struct Line {
    heard: mpsc::UnboundedSender<ParticipantId>,
    up: mpsc::UnboundedSender<ParticipantId>,
    participant: ParticipantId,
}

struct Lines {
    heard: mpsc::UnboundedSender<ParticipantId>,
    up: mpsc::UnboundedSender<ParticipantId>,
}

#[async_trait]
impl InProcessAiSessionFactory for Lines {
    async fn create(
        &self,
        request: InProcessAiSessionRequest,
    ) -> Result<Box<dyn InProcessAiSession>> {
        Ok(Box::new(Line {
            heard: self.heard.clone(),
            up: self.up.clone(),
            participant: request.participant_id,
        }))
    }
}

#[async_trait]
impl InProcessAiSession for Line {
    async fn run(
        self: Box<Self>,
        mut media: InProcessAiMedia,
        mut lifecycle: InProcessAiSessionLifecycle,
        cancellation: CancellationToken,
    ) -> Result<()> {
        let _ = self.up.send(self.participant.clone());
        loop {
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => return Ok(()),
                request = lifecycle.recv() => {
                    let Some(request) = request else { return Ok(()) };
                    request.acknowledge();
                }
                frame = media.recv() => {
                    if frame.is_none() {
                        return Ok(());
                    }
                    let _ = self.heard.send(self.participant.clone());
                }
            }
        }
    }
}

/// An agent that only says goodbye, with speech recognition that hears
/// nothing.
struct Agent;

#[async_trait]
impl AsrProvider for Agent {
    async fn open_stream(&self, _: ConnectionId, _: AsrConfig) -> Result<Box<dyn AsrStream>> {
        Ok(Box::new(Agent))
    }
}

#[async_trait]
impl AsrStream for Agent {
    async fn push(&self, _: MediaFrame) -> Result<()> {
        Ok(())
    }
    async fn next(&self) -> Option<AsrResult> {
        std::future::pending().await
    }
    async fn close(&self) -> Result<()> {
        Ok(())
    }
}

#[async_trait]
impl DialogProvider for Agent {
    async fn open(&self, _: DialogContext) -> Result<Box<dyn DialogSession>> {
        Ok(Box::new(Agent))
    }
}

#[async_trait]
impl DialogSession for Agent {
    async fn start(&mut self) -> Result<DialogAction> {
        Ok(DialogAction::HangUp {
            say: Some(Speech::new("That is all done. Goodbye.")),
        })
    }

    async fn turn(&mut self, _: &AsrResult) -> Result<DialogAction> {
        panic!("the caller gets no turn after the goodbye")
    }
}

#[async_trait]
impl TtsProvider for Agent {
    async fn synthesize(&self, _: TtsRequest) -> Result<Box<dyn TtsPlayback>> {
        Ok(Box::new(Goodbye(std::sync::atomic::AtomicUsize::new(0))))
    }
}

/// [`FRAMES`] 20 ms of silence, already in the line's codec, as a provider
/// asked for the destination codec would give it.
struct Goodbye(std::sync::atomic::AtomicUsize);

#[async_trait]
impl TtsPlayback for Goodbye {
    fn audio_format(&self) -> TtsAudioFormat {
        TtsAudioFormat::Encoded {
            codec: InProcessAiConfig::default().codec,
        }
    }
    async fn next_frame(&self) -> Option<MediaFrame> {
        if self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == FRAMES {
            return None;
        }
        Some(MediaFrame {
            stream_id: StreamId::new(),
            kind: StreamKind::Audio,
            // 20 ms of 16 kHz mono 16-bit samples.
            payload: Bytes::from(vec![0u8; 640]),
            timestamp_rtp: 0,
            captured_at: chrono::Utc::now(),
            payload_type: None,
        })
    }
    async fn cancel(&self) -> Result<()> {
        Ok(())
    }
}

/// An in-process line in `session`, as `participant`.
async fn join(
    orchestrator: &Orchestrator,
    session: &SessionId,
    participant: &ParticipantId,
) -> ConnectionId {
    orchestrator
        .originate_connection(
            OriginateRequest::new(
                session.clone(),
                participant.clone(),
                "line",
                Direction::Outbound,
                CapabilityDescriptor {
                    audio_codecs: vec![InProcessAiConfig::default().codec],
                    ..CapabilityDescriptor::default()
                },
            )
            .with_transport(Transport::InProcessAi)
            .with_context(AiOriginateContext {
                // The adapter's default is one line per Session.
                ai_session_id: Some(AiSessionId::new()),
                ..AiOriginateContext::default()
            }),
        )
        .await
        .expect("originate a line")
        .connection
        .id
}

async fn until(what: &str, mut done: impl FnMut() -> bool) {
    tokio::time::timeout(DEADLINE, async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting until {what}"));
}

#[tokio::test]
async fn the_agent_says_goodbye_then_hangs_up_only_its_own_call() {
    let (heard_sender, mut heard) = mpsc::unbounded_channel();
    let (up_sender, mut up) = mpsc::unbounded_channel();
    let adapter = InProcessAiAdapter::new(
        InProcessAiConfig::default(),
        Arc::new(Lines {
            heard: heard_sender,
            up: up_sender,
        }),
    )
    .expect("valid adapter");
    let orchestrator = Orchestrator::new(Config::default());
    orchestrator
        .register(Arc::clone(&adapter) as Arc<dyn ConnectionAdapter>)
        .expect("register adapter");
    let conversation = orchestrator
        .open_conversation(
            TenantId::new(),
            ConversationPolicy::default(),
            HashMap::new(),
        )
        .await
        .expect("open conversation");
    let session = orchestrator
        .start_session(conversation, SessionMedium::Voice, vec![])
        .await
        .expect("start session");
    let (caller, colleague) = (ParticipantId::new(), ParticipantId::new());
    let caller_line = join(&orchestrator, &session, &caller).await;
    let colleague_line = join(&orchestrator, &session, &colleague).await;
    // Both lines carry audio once their sessions run.
    for _ in 0..2 {
        tokio::time::timeout(DEADLINE, up.recv())
            .await
            .expect("timed out waiting for the lines")
            .expect("lines open");
    }
    let agent = Arc::new(Agent);
    orchestrator.register_asr_provider("agent", agent.clone());
    orchestrator.register_dialog_provider("agent", agent.clone());
    orchestrator.register_tts_provider("agent", agent);
    let mut events = orchestrator.subscribe_events();
    let attachment = orchestrator
        .attach_ai(caller_line.clone(), AiAttachOptions::new("agent"))
        .await
        .expect("attach the agent");

    // The caller hears the whole goodbye, and the colleague none of it.
    for _ in 0..FRAMES {
        let listener = tokio::time::timeout(DEADLINE, heard.recv())
            .await
            .expect("timed out waiting for the goodbye")
            .expect("lines open");
        assert_eq!(listener, caller);
    }
    until("the caller is hung up", || {
        orchestrator.connection_transport(&caller_line).is_err()
    })
    .await;
    let outcome = tokio::time::timeout(DEADLINE, async {
        loop {
            if let Ok(Event::AiTerminated {
                attachment_id,
                outcome,
                ..
            }) = events.recv().await
            {
                if attachment_id == attachment {
                    return outcome;
                }
            }
        }
    })
    .await
    .expect("the attachment ends");
    assert_eq!(outcome, AiTerminalOutcome::Ended);

    assert!(orchestrator.connection_transport(&colleague_line).is_ok());
    let session = orchestrator.session(&session).expect("session kept");
    assert_ne!(
        session.read().expect("session lock").state,
        SessionState::Ended
    );
    assert!(heard.try_recv().is_err(), "nothing more was played");
}
