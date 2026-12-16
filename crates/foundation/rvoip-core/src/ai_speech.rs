//! Caller speech for AI attachments: the ASR results of one attachment, which
//! can interrupt a reply without being lost.

use std::collections::VecDeque;
use std::convert::Infallible;
use std::future::Future;
use std::pin::Pin;

use tracing::warn;

use crate::harness::{AsrResult, AsrStream};

/// Final results without text that one attachment holds during replies.
pub(crate) const EMPTY_FINALS_CAPACITY: usize = 64;

type NextResult<'a> = Pin<Box<dyn Future<Output = Option<AsrResult>> + Send + 'a>>;

/// Reads an [`AsrStream`] one result at a time.
pub(crate) struct AiSpeech<'a> {
    stream: &'a dyn AsrStream,
    /// The wait in progress. It outlives whatever else the attachment turns
    /// to: `AsrStream::next` is not documented as cancel safe, so dropping it
    /// could lose speech.
    pending: Option<NextResult<'a>>,
    /// Results that came in while a reply was being prepared or played, or a
    /// partial result was being handled, and are not yet handled themselves.
    /// In order: empty finals, then at most one with speech.
    held: VecDeque<AsrResult>,
    ended: bool,
    warned: bool,
}

/// Whether the caller said anything. Some providers report silence as results
/// without text.
pub(crate) fn has_speech(result: &AsrResult) -> bool {
    !result.text.trim().is_empty()
}

impl<'a> AiSpeech<'a> {
    pub(crate) fn new(stream: &'a dyn AsrStream) -> Self {
        Self {
            stream,
            pending: None,
            held: VecDeque::new(),
            ended: false,
            warned: false,
        }
    }

    /// Wait until a result with speech is held, without handing it out. Reads
    /// past results without text: a final one is kept for [`Self::next`], a
    /// partial one needs no handling. Pends forever once the stream has ended:
    /// that does not interrupt a reply. Cancel safe.
    pub(crate) async fn arrived(&mut self) {
        if self.is_waiting() {
            return;
        }
        let mut empties = 0usize;
        while !self.ended {
            let Some(result) = self.receive().await else {
                self.ended = true;
                break;
            };
            if has_speech(&result) {
                self.held.push_back(result);
                return;
            }
            if result.is_final {
                self.hold_empty(result);
            }
            // A provider that always has an empty result ready must not keep
            // the reply from being polled.
            empties += 1;
            if empties % 64 == 0 {
                tokio::task::yield_now().await;
            }
        }
        std::future::pending().await
    }

    /// Whether speech has already arrived and waits to be handed out.
    pub(crate) fn is_waiting(&self) -> bool {
        self.held.back().is_some_and(has_speech)
    }

    /// The next result, or `None` at the end of the stream. Cancel safe.
    pub(crate) async fn next(&mut self) -> Option<AsrResult> {
        match self.held.pop_front() {
            Some(result) => Some(result),
            None if self.ended => None,
            None => self.receive().await,
        }
    }

    /// Read on while the session handles a partial result, so that a slow
    /// session next sees what the caller said last, not a backlog. Holds one
    /// result for [`Self::next`]: the latest partial one with speech, until a
    /// final one takes its place and stops the reading. Never returns. Cancel
    /// safe.
    pub(crate) async fn keep_latest_partial(&mut self) -> Infallible {
        let mut read = 0usize;
        while !self.ended && !self.held.back().is_some_and(|held| held.is_final) {
            match self.receive().await {
                None => self.ended = true,
                // The utterance's final result says it all, so it replaces
                // the partial one as well.
                Some(result) if result.is_final || has_speech(&result) => {
                    self.held.clear();
                    self.held.push_back(result);
                }
                Some(_) => {}
            }
            // Let the session run even if a result is always ready.
            read += 1;
            if read % 64 == 0 {
                tokio::task::yield_now().await;
            }
        }
        std::future::pending().await
    }

    /// When the queue is full the new result is dropped: that loses a turn
    /// without text, where to stop reading would stop speech from
    /// interrupting.
    fn hold_empty(&mut self, result: AsrResult) {
        if self.held.len() < EMPTY_FINALS_CAPACITY {
            self.held.push_back(result);
            return;
        }
        metrics::counter!("rvoip_ai_input_dropped_total", "kind" => "empty_transcript")
            .increment(1);
        if !self.warned {
            self.warned = true;
            warn!("too many empty ASR results during AI replies; dropping further ones");
        }
    }

    async fn receive(&mut self) -> Option<AsrResult> {
        let stream = self.stream;
        let next = self.pending.get_or_insert_with(|| stream.next()).await;
        self.pending = None;
        next
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::Result;
    use crate::ids::StreamId;
    use crate::stream::MediaFrame;
    use std::sync::Mutex;

    /// Yields its results without ever waiting, then ends.
    struct Ready(Mutex<VecDeque<AsrResult>>);

    #[async_trait::async_trait]
    impl AsrStream for Ready {
        async fn push(&self, _: MediaFrame) -> Result<()> {
            Ok(())
        }
        async fn next(&self) -> Option<AsrResult> {
            self.0.lock().unwrap().pop_front()
        }
        async fn close(&self) -> Result<()> {
            Ok(())
        }
    }

    fn ready(results: impl IntoIterator<Item = (String, bool)>) -> Ready {
        Ready(Mutex::new(
            results
                .into_iter()
                .map(|(text, is_final)| AsrResult {
                    stream_id: StreamId::new(),
                    speaker: None,
                    text,
                    confidence: 1.0,
                    is_final,
                })
                .collect(),
        ))
    }

    #[tokio::test]
    async fn speech_behind_more_empty_finals_than_fit_still_interrupts() {
        // Blanks of growing length, to tell them apart.
        let stream = ready(
            (0..EMPTY_FINALS_CAPACITY + 200)
                .map(|length| (" ".repeat(length), true))
                .chain([("hello".into(), true)]),
        );
        let mut speech = AiSpeech::new(&stream);
        speech.arrived().await;
        speech.arrived().await;
        for length in 0..EMPTY_FINALS_CAPACITY {
            assert_eq!(speech.next().await.unwrap().text.len(), length);
        }
        assert_eq!(speech.next().await.unwrap().text, "hello");
        assert!(speech.next().await.is_none());
    }

    #[tokio::test]
    async fn endless_empty_results_do_not_block_the_task() {
        struct Endless;
        #[async_trait::async_trait]
        impl AsrStream for Endless {
            async fn push(&self, _: MediaFrame) -> Result<()> {
                Ok(())
            }
            async fn next(&self) -> Option<AsrResult> {
                ready([(String::new(), false)]).next().await
            }
            async fn close(&self) -> Result<()> {
                Ok(())
            }
        }
        let mut speech = AiSpeech::new(&Endless);
        let waited = std::time::Duration::from_millis(20);
        assert!(tokio::time::timeout(waited, speech.arrived())
            .await
            .is_err());
    }

    #[tokio::test]
    async fn the_end_of_the_stream_does_not_interrupt_and_follows_held_results() {
        let stream = ready([(String::new(), false), (String::new(), true)]);
        let mut speech = AiSpeech::new(&stream);
        let waited = std::time::Duration::from_millis(20);
        assert!(tokio::time::timeout(waited, speech.arrived())
            .await
            .is_err());
        assert!(speech.next().await.unwrap().is_final);
        assert!(speech.next().await.is_none());
    }

    fn partial(text: &str) -> (String, bool) {
        (text.into(), false)
    }

    /// Read ahead as far as possible, as during a slow `on_partial`.
    async fn read_ahead(speech: &mut AiSpeech<'_>) {
        let waited = std::time::Duration::from_millis(20);
        assert!(tokio::time::timeout(waited, speech.keep_latest_partial())
            .await
            .is_err());
    }

    #[tokio::test]
    async fn partials_do_not_pile_up_and_the_final_is_next() {
        let stream = ready((0..10_000).map(|n| partial(&format!("word {n}"))).chain([
            ("the end".into(), true),
            partial("next"),
            (" ".into(), true),
        ]));
        let mut speech = AiSpeech::new(&stream);
        assert_eq!(speech.next().await.unwrap().text, "word 0");
        read_ahead(&mut speech).await;
        assert_eq!(speech.held.len(), 1);
        let last = speech.next().await.unwrap();
        assert!(last.is_final);
        assert_eq!(last.text, "the end");
        // Nothing was read past the final result, or lost after it.
        assert_eq!(speech.next().await.unwrap().text, "next");
        assert!(speech.next().await.unwrap().is_final);
        assert!(speech.next().await.is_none());
    }

    #[tokio::test]
    async fn the_latest_partial_survives_blanks_and_the_end_of_the_stream() {
        let stream = ready([partial("a"), partial("a b"), partial(" ")]);
        let mut speech = AiSpeech::new(&stream);
        assert_eq!(speech.next().await.unwrap().text, "a");
        read_ahead(&mut speech).await;
        assert_eq!(speech.next().await.unwrap().text, "a b");
        assert!(speech.next().await.is_none());
    }
}
