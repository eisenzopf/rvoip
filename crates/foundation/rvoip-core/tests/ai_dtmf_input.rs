//! Caller DTMF reaches the `DialogSession` of an `attach_ai` attachment: each
//! keypress once, in order, never during a turn, and only when its provider
//! asks for it.

use async_trait::async_trait;
use bytes::Bytes;
use rvoip_core::adapter::{AdapterEvent, EndReason};
use rvoip_core::commands::{AiAttachOptions, AttachmentRef};
use rvoip_core::error::{Result as RvResult, RvoipError};
use rvoip_core::events::{AiTerminalFailure, AiTerminalOutcome, Event};
use rvoip_core::harness::{
    AsrConfig, AsrProvider, AsrResult, AsrStream, DialogAction, DialogContext, DialogInput,
    DialogInputEvent, DialogInputKind, DialogProvider, DialogSession, TtsAudioFormat, TtsPlayback,
    TtsProvider, TtsRequest,
};
use rvoip_core::ids::{AiAttachmentId, ConnectionId, StreamId};
use rvoip_core::stream::{MediaFrame, MediaStream as _};
use rvoip_testkit::{accepted_inbound_call, AcceptedCall};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{broadcast, mpsc, Notify};

const DEADLINE: Duration = Duration::from_secs(5);

/// What the providers saw, in order.
#[derive(Clone, Debug, PartialEq)]
enum Step {
    TurnStarted,
    TurnFinished,
    Digit(char),
    Synthesize,
    PlaybackCancelled,
}

#[derive(Default)]
struct Log(Mutex<Vec<Step>>);

impl Log {
    fn push(&self, step: Step) {
        self.0.lock().unwrap().push(step);
    }
    fn steps(&self) -> Vec<Step> {
        self.0.lock().unwrap().clone()
    }
    async fn wait_for(&self, step: Step, count: usize) {
        tokio::time::timeout(DEADLINE, async {
            while self.steps().iter().filter(|seen| **seen == step).count() < count {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {count} x {step:?}"));
    }
}

/// An ASR stream that yields what the test sends it.
struct ScriptedAsr {
    results: Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<AsrResult>>>,
    next_calls: Arc<AtomicUsize>,
}

struct ScriptedAsrStream {
    results: Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<AsrResult>>>,
    next_calls: Arc<AtomicUsize>,
}

#[async_trait]
impl AsrProvider for ScriptedAsr {
    async fn open_stream(&self, _: ConnectionId, _: AsrConfig) -> RvResult<Box<dyn AsrStream>> {
        Ok(Box::new(ScriptedAsrStream {
            results: self.results.clone(),
            next_calls: self.next_calls.clone(),
        }))
    }
}

#[async_trait]
impl AsrStream for ScriptedAsrStream {
    async fn push(&self, _: MediaFrame) -> RvResult<()> {
        Ok(())
    }
    async fn next(&self) -> Option<AsrResult> {
        self.next_calls.fetch_add(1, Ordering::SeqCst);
        self.results.lock().await.recv().await
    }
    async fn close(&self) -> RvResult<()> {
        Ok(())
    }
}

fn transcript() -> AsrResult {
    AsrResult {
        stream_id: StreamId::new(),
        speaker: None,
        text: "hello".into(),
        confidence: 1.0,
        is_final: true,
    }
}

fn say() -> DialogAction {
    DialogAction::Say {
        text: "reply".into(),
        voice: None,
    }
}

/// Accepts DTMF. `turn` waits for `release_turn` when `hold_turn` is set.
struct KeypadDialog {
    log: Arc<Log>,
    inputs: Mutex<Vec<DialogInput>>,
    hold_turn: AtomicBool,
    release_turn: Notify,
    turn_action: DialogAction,
    /// Results of successive `on_input` calls; `Listen` once exhausted.
    input_actions: Mutex<VecDeque<RvResult<DialogAction>>>,
}

impl KeypadDialog {
    fn new(
        log: &Arc<Log>,
        turn_action: DialogAction,
        input_actions: Vec<RvResult<DialogAction>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            log: log.clone(),
            inputs: Mutex::default(),
            hold_turn: AtomicBool::new(false),
            release_turn: Notify::new(),
            turn_action,
            input_actions: Mutex::new(input_actions.into()),
        })
    }
}

/// The provider and the session of a [`KeypadDialog`] the test watches.
struct Keypad(Arc<KeypadDialog>);

#[async_trait]
impl DialogProvider for Keypad {
    async fn open(&self, _: DialogContext) -> RvResult<Box<dyn DialogSession>> {
        Ok(Box::new(Keypad(self.0.clone())))
    }
    fn supports_input(&self, kind: DialogInputKind) -> bool {
        kind == DialogInputKind::Dtmf
    }
}

#[async_trait]
impl DialogSession for Keypad {
    async fn turn(&mut self, _: &AsrResult) -> RvResult<DialogAction> {
        self.0.log.push(Step::TurnStarted);
        if self.0.hold_turn.load(Ordering::SeqCst) {
            self.0.release_turn.notified().await;
        }
        self.0.log.push(Step::TurnFinished);
        Ok(self.0.turn_action.clone())
    }
    async fn on_input(&mut self, input: &DialogInput) -> RvResult<DialogAction> {
        let DialogInputEvent::Dtmf { digit, .. } = &input.event else {
            panic!("unexpected input kind");
        };
        self.0.inputs.lock().unwrap().push(input.clone());
        self.0.log.push(Step::Digit(*digit));
        self.0
            .input_actions
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Ok(DialogAction::Listen))
    }
}

/// Written before DTMF input existed: implements `turn` only.
#[derive(Clone)]
struct SpeechOnlyDialog {
    log: Arc<Log>,
    action: DialogAction,
}

#[async_trait]
impl DialogProvider for SpeechOnlyDialog {
    async fn open(&self, _: DialogContext) -> RvResult<Box<dyn DialogSession>> {
        Ok(Box::new(self.clone()))
    }
}

#[async_trait]
impl DialogSession for SpeechOnlyDialog {
    async fn turn(&mut self, _: &AsrResult) -> RvResult<DialogAction> {
        self.log.push(Step::TurnFinished);
        Ok(self.action.clone())
    }
}

/// One 20 ms PCM frame, then the end, or a reply that never ends.
struct ScriptedTts {
    log: Arc<Log>,
    endless: bool,
}

struct ScriptedPlayback {
    log: Arc<Log>,
    endless: bool,
    sent: AtomicBool,
}

#[async_trait]
impl TtsProvider for ScriptedTts {
    async fn synthesize(&self, _: TtsRequest) -> RvResult<Box<dyn TtsPlayback>> {
        self.log.push(Step::Synthesize);
        Ok(Box::new(ScriptedPlayback {
            log: self.log.clone(),
            endless: self.endless,
            sent: AtomicBool::new(false),
        }))
    }
}

#[async_trait]
impl TtsPlayback for ScriptedPlayback {
    fn audio_format(&self) -> TtsAudioFormat {
        TtsAudioFormat::PcmS16Le {
            sample_rate_hz: 8_000,
        }
    }
    async fn next_frame(&self) -> Option<MediaFrame> {
        if self.sent.swap(true, Ordering::SeqCst) {
            if self.endless {
                std::future::pending::<()>().await;
            }
            return None;
        }
        Some(MediaFrame {
            stream_id: StreamId::new(),
            kind: rvoip_core::stream::StreamKind::Audio,
            payload: Bytes::from(vec![0u8; 320]),
            timestamp_rtp: 0,
            captured_at: chrono::Utc::now(),
            payload_type: None,
        })
    }
    async fn cancel(&self) -> RvResult<()> {
        self.log.push(Step::PlaybackCancelled);
        Ok(())
    }
}

struct Fixture {
    call: AcceptedCall,
    events: broadcast::Receiver<Event>,
    speech: mpsc::UnboundedSender<AsrResult>,
    next_calls: Arc<AtomicUsize>,
    attachment: AiAttachmentId,
}

impl Fixture {
    async fn attach(log: &Arc<Log>, dialog: Arc<dyn DialogProvider>, endless_tts: bool) -> Self {
        let call = accepted_inbound_call(None).await;
        let (speech, results) = mpsc::unbounded_channel();
        let next_calls = Arc::new(AtomicUsize::new(0));
        call.orch.register_asr_provider(
            "ai",
            Arc::new(ScriptedAsr {
                results: Arc::new(tokio::sync::Mutex::new(results)),
                next_calls: next_calls.clone(),
            }),
        );
        call.orch.register_dialog_provider("ai", dialog);
        call.orch.register_tts_provider(
            "ai",
            Arc::new(ScriptedTts {
                log: log.clone(),
                endless: endless_tts,
            }),
        );
        let attachment = call
            .orch
            .attach_ai(call.connection_id.clone(), AiAttachOptions::new("ai"))
            .await
            .expect("attach AI");
        let events = call.orch.subscribe_events();
        Self {
            call,
            events,
            speech,
            next_calls,
            attachment,
        }
    }

    /// Report `digits` as the transport does, and wait until core handled it.
    async fn press(&mut self, digits: &str) {
        self.call
            .events
            .send(AdapterEvent::Dtmf {
                connection_id: self.call.connection_id.clone(),
                digits: digits.into(),
                duration_ms: 80,
            })
            .await
            .expect("send DTMF event");
        self.wait_event(|event| matches!(event, Event::DtmfReceived { .. }))
            .await;
    }

    async fn wait_event(&mut self, matches: impl Fn(&Event) -> bool) -> Event {
        tokio::time::timeout(DEADLINE, async {
            loop {
                let event = self.events.recv().await.expect("event channel open");
                if matches(&event) {
                    return event;
                }
            }
        })
        .await
        .expect("timed out waiting for an event")
    }

    async fn outcome(&mut self) -> AiTerminalOutcome {
        match self
            .wait_event(|event| matches!(event, Event::AiTerminated { .. }))
            .await
        {
            Event::AiTerminated { outcome, .. } => outcome,
            _ => unreachable!(),
        }
    }
}

/// Real RFC 4733 packets through media-core: start, updates and three end
/// packets per keypress, the same key twice.
#[tokio::test]
async fn multi_packet_rfc4733_keypresses_are_each_delivered_once() {
    use rvoip_media_core::relay::controller::{MediaConfig, MediaSessionController};
    use rvoip_media_core::relay::DialogId;
    use rvoip_rtp_core::packet::RtpPacket;

    let log = Arc::new(Log::default());
    let dialog = KeypadDialog::new(&log, DialogAction::Listen, vec![]);
    let fixture = Fixture::attach(&log, Arc::new(Keypad(dialog.clone())), false).await;

    let controller = MediaSessionController::new();
    let media = DialogId::new("ai-dtmf-input");
    let peer = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    controller
        .start_media(
            media.clone(),
            MediaConfig {
                local_addr: "127.0.0.1:0".parse().unwrap(),
                remote_addr: Some(peer.local_addr().unwrap()),
                preferred_codec: None,
                parameters: HashMap::new(),
            },
        )
        .await
        .unwrap();
    let (digits_tx, mut digits_rx) = mpsc::channel(8);
    controller
        .set_dtmf_callback(media.clone(), digits_tx)
        .await
        .unwrap();
    // What the SIP adapter does with each decoded digit.
    let adapter_events = fixture.call.events.clone();
    let connection_id = fixture.call.connection_id.clone();
    tokio::spawn(async move {
        while let Some(notification) = digits_rx.recv().await {
            let _ = adapter_events
                .send(AdapterEvent::Dtmf {
                    connection_id: connection_id.clone(),
                    digits: notification.digit.to_string(),
                    duration_ms: notification.duration_ms,
                })
                .await;
        }
    });

    let port = controller
        .get_session_info(&media)
        .await
        .unwrap()
        .rtp_port
        .unwrap();
    let mut sequence = 0u16;
    for (press, event) in [5u8, 5, 11].into_iter().enumerate() {
        // (end bit, duration in 8 kHz ticks)
        for (end, duration) in [
            (0x00, 160u16),
            (0x00, 320),
            (0x00, 480),
            (0x80, 640),
            (0x80, 640),
            (0x80, 640),
        ] {
            sequence += 1;
            let [high, low] = duration.to_be_bytes();
            let packet = RtpPacket::new_with_payload(
                101,
                sequence,
                8_000 + press as u32 * 4_000,
                0x1357_9bdf,
                Bytes::from(vec![event, end | 10, high, low]),
            )
            .serialize()
            .unwrap();
            peer.send_to(&packet, ("127.0.0.1", port)).await.unwrap();
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    log.wait_for(Step::Digit('#'), 1).await;
    // Room for a late duplicate to show up.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        log.steps(),
        [Step::Digit('5'), Step::Digit('5'), Step::Digit('#')]
    );
    for input in dialog.inputs.lock().unwrap().iter() {
        assert_eq!(input.connection_id, fixture.call.connection_id);
        assert_eq!(input.stream_id, Some(fixture.call.stream.id()));
        assert!(matches!(
            input.event,
            DialogInputEvent::Dtmf {
                duration_ms: 80,
                ..
            }
        ));
    }
    controller.stop_media(&media).await.unwrap();
}

#[tokio::test]
async fn digits_during_a_turn_wait_for_it_and_replace_its_reply() {
    let log = Arc::new(Log::default());
    let dialog = KeypadDialog::new(&log, say(), vec![]);
    dialog.hold_turn.store(true, Ordering::SeqCst);
    let mut fixture = Fixture::attach(&log, Arc::new(Keypad(dialog.clone())), false).await;

    fixture.speech.send(transcript()).unwrap();
    log.wait_for(Step::TurnStarted, 1).await;
    fixture.press("1").await;
    // One transport event may carry several digits.
    fixture.press("12").await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(log.steps(), [Step::TurnStarted]);

    dialog.release_turn.notify_one();
    log.wait_for(Step::Digit('2'), 1).await;
    assert_eq!(
        log.steps(),
        [
            Step::TurnStarted,
            Step::TurnFinished,
            Step::Digit('1'),
            Step::Digit('1'),
            Step::Digit('2'),
        ],
        "the stale reply must not be synthesized"
    );
}

#[tokio::test]
async fn a_digit_cuts_off_playback_and_its_own_reply_is_spoken() {
    let log = Arc::new(Log::default());
    let dialog = KeypadDialog::new(&log, say(), vec![Ok(say())]);
    let mut fixture = Fixture::attach(&log, Arc::new(Keypad(dialog)), true).await;
    let mut spoken = fixture.call.stream.take_outbound().expect("outbound audio");

    fixture.speech.send(transcript()).unwrap();
    tokio::time::timeout(DEADLINE, spoken.recv())
        .await
        .expect("the first reply starts")
        .expect("outbound open");
    fixture.press("7").await;
    tokio::time::timeout(DEADLINE, spoken.recv())
        .await
        .expect("the reply to the digit starts")
        .expect("outbound open");
    assert_eq!(
        log.steps(),
        [
            Step::TurnStarted,
            Step::TurnFinished,
            Step::Synthesize,
            Step::PlaybackCancelled,
            Step::Digit('7'),
            Step::Synthesize,
        ]
    );
}

#[tokio::test]
async fn digits_do_not_restart_the_pending_asr_wait() {
    let log = Arc::new(Log::default());
    let dialog = KeypadDialog::new(&log, DialogAction::Listen, vec![]);
    let mut fixture = Fixture::attach(&log, Arc::new(Keypad(dialog)), false).await;

    fixture.press("12").await;
    fixture.press("3").await;
    log.wait_for(Step::Digit('3'), 1).await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(
        fixture.next_calls.load(Ordering::SeqCst),
        1,
        "dropping a pending AsrStream::next could lose speech"
    );
    fixture.speech.send(transcript()).unwrap();
    log.wait_for(Step::TurnFinished, 1).await;
}

#[tokio::test]
async fn on_input_can_end_the_attachment_and_its_error_is_a_provider_failure() {
    for (action, expected) in [
        (Ok(DialogAction::End), AiTerminalOutcome::Ended),
        (
            Err(RvoipError::InvalidState("keypad failure")),
            AiTerminalOutcome::Failed(AiTerminalFailure::Provider),
        ),
    ] {
        let log = Arc::new(Log::default());
        let dialog = KeypadDialog::new(&log, DialogAction::Listen, vec![action]);
        let mut fixture = Fixture::attach(&log, Arc::new(Keypad(dialog)), false).await;
        // Caller audio, as on a live call: the media graph notices that the
        // attachment's tap closed when it next has a frame for it.
        let stream = fixture.call.stream.clone();
        let audio = tokio::spawn(async move {
            while stream
                .push_inbound(stream.frame(vec![0xff; 160], 0))
                .await
                .is_ok()
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        });
        fixture.press("12").await;
        assert_eq!(fixture.outcome().await, expected);
        assert_eq!(log.steps(), [Step::Digit('1')], "later digits are dropped");
        assert_eq!(fixture.call.orch.ai_attachment_count(), 0);
        // With the attachment gone, digits still reach the application.
        fixture.press("3").await;
        assert_eq!(log.steps(), [Step::Digit('1')]);
        audio.abort();
    }
}

/// Detaching, or the Connection ending, while keypresses wait behind a turn
/// discards them and tears the attachment down promptly.
#[tokio::test]
async fn teardown_discards_queued_digits() {
    for connection_ends in [false, true] {
        let log = Arc::new(Log::default());
        let dialog = KeypadDialog::new(&log, DialogAction::Listen, vec![]);
        dialog.hold_turn.store(true, Ordering::SeqCst);
        let mut fixture = Fixture::attach(&log, Arc::new(Keypad(dialog)), false).await;
        fixture.speech.send(transcript()).unwrap();
        log.wait_for(Step::TurnStarted, 1).await;
        fixture.press("1234").await;

        if connection_ends {
            fixture
                .call
                .events
                .send(AdapterEvent::Ended {
                    connection_id: fixture.call.connection_id.clone(),
                    reason: EndReason::Normal,
                })
                .await
                .unwrap();
        } else {
            let attachment = AttachmentRef::Ai(fixture.attachment.clone());
            fixture.call.orch.detach(attachment).await.unwrap();
        }
        let outcome = if connection_ends {
            AiTerminalOutcome::Ended
        } else {
            AiTerminalOutcome::Cancelled
        };
        assert_eq!(fixture.outcome().await, outcome);
        assert_eq!(fixture.call.orch.ai_attachment_count(), 0);
        assert_eq!(log.steps(), [Step::TurnStarted]);
    }
}

/// A keypress does not cut off a reply when the provider did not opt in.
#[tokio::test]
async fn a_digit_leaves_playback_alone_without_opt_in() {
    let log = Arc::new(Log::default());
    let dialog = Arc::new(SpeechOnlyDialog {
        log: log.clone(),
        action: say(),
    });
    let mut fixture = Fixture::attach(&log, dialog, true).await;
    let mut spoken = fixture.call.stream.take_outbound().expect("outbound audio");
    fixture.speech.send(transcript()).unwrap();
    tokio::time::timeout(DEADLINE, spoken.recv())
        .await
        .expect("the reply starts")
        .expect("outbound open");
    fixture.press("7").await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(log.steps(), [Step::TurnFinished, Step::Synthesize]);
}

#[tokio::test]
async fn a_dialog_session_without_on_input_behaves_as_before() {
    let log = Arc::new(Log::default());
    let dialog = Arc::new(SpeechOnlyDialog {
        log: log.clone(),
        action: DialogAction::Listen,
    });
    assert!(!dialog.supports_input(DialogInputKind::Dtmf));
    let mut fixture = Fixture::attach(&log, dialog, false).await;

    fixture.press("1").await;
    fixture.speech.send(transcript()).unwrap();
    log.wait_for(Step::TurnFinished, 1).await;
    fixture.press("2").await;
    fixture.speech.send(transcript()).unwrap();
    log.wait_for(Step::TurnFinished, 2).await;
    assert_eq!(log.steps(), [Step::TurnFinished, Step::TurnFinished]);
    assert_eq!(fixture.call.orch.ai_attachment_count(), 1);
}
