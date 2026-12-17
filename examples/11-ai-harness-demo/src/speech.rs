//! Scripted speech providers: the part you replace with real ones. They need
//! no account and no network.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use rvoip_core::error::Result;
use rvoip_core::ids::{ConnectionId, StreamId};
use rvoip_core::stream::{MediaFrame, StreamKind};
use rvoip_harness::{
    AsrConfig, AsrProvider, AsrResult, AsrStream, TtsAudioFormat, TtsPlayback, TtsProvider,
    TtsRequest,
};
use tokio::sync::{mpsc, Mutex};

use crate::trace::{Moment, Trace};

/// "Recognizes" the lines of the script. A real provider makes them out of the
/// caller's audio, which this one is given and ignores.
#[derive(Clone)]
pub struct ScriptedAsr {
    lines: Arc<Mutex<mpsc::UnboundedReceiver<String>>>,
}

impl ScriptedAsr {
    pub fn new() -> (Self, mpsc::UnboundedSender<String>) {
        let (sender, lines) = mpsc::unbounded_channel();
        let lines = Arc::new(Mutex::new(lines));
        (Self { lines }, sender)
    }
}

#[async_trait]
impl AsrProvider for ScriptedAsr {
    async fn open_stream(&self, _: ConnectionId, _: AsrConfig) -> Result<Box<dyn AsrStream>> {
        Ok(Box::new(self.clone()))
    }
}

#[async_trait]
impl AsrStream for ScriptedAsr {
    async fn push(&self, _audio: MediaFrame) -> Result<()> {
        Ok(())
    }

    async fn next(&self) -> Option<AsrResult> {
        let text = self.lines.lock().await.recv().await?;
        Some(AsrResult {
            stream_id: StreamId::new(),
            speaker: None,
            text,
            confidence: 1.0,
            is_final: true,
        })
    }

    async fn close(&self) -> Result<()> {
        Ok(())
    }
}

/// "Speaks" a soft tone, longer for longer texts.
pub struct ToneTts {
    pub trace: Arc<Trace>,
}

struct Tone {
    trace: Arc<Trace>,
    text: String,
    frames_left: AtomicUsize,
}

#[async_trait]
impl TtsProvider for ToneTts {
    async fn synthesize(&self, request: TtsRequest) -> Result<Box<dyn TtsPlayback>> {
        self.trace.add(Moment::AgentSpeaks(request.text.clone()));
        let words = request.text.split_whitespace().count();
        Ok(Box::new(Tone {
            trace: Arc::clone(&self.trace),
            text: request.text,
            // 80 ms a word, in frames of 20 ms.
            frames_left: AtomicUsize::new(words * 4),
        }))
    }
}

#[async_trait]
impl TtsPlayback for Tone {
    fn audio_format(&self) -> TtsAudioFormat {
        TtsAudioFormat::PcmS16Le {
            sample_rate_hz: 8_000,
        }
    }

    /// rvoip sends the frames at the speed they are heard, and stops asking
    /// when the caller interrupts.
    async fn next_frame(&self) -> Option<MediaFrame> {
        if self.frames_left.load(Ordering::Relaxed) == 0 {
            self.trace.add(Moment::AgentFinished(self.text.clone()));
            return None;
        }
        self.frames_left.fetch_sub(1, Ordering::Relaxed);
        let samples = (0..160).map(|n| if n % 20 < 10 { 1_000_i16 } else { -1_000 });
        Some(MediaFrame {
            stream_id: StreamId::new(),
            kind: StreamKind::Audio,
            payload: Bytes::from_iter(samples.flat_map(i16::to_le_bytes)),
            timestamp_rtp: 0,
            captured_at: chrono::Utc::now(),
            payload_type: None,
        })
    }

    async fn cancel(&self) -> Result<()> {
        Ok(())
    }
}
