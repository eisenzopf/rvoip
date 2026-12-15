//! Caller speech for AI attachments: the ASR results of one attachment, which
//! can interrupt a reply without being lost.

use std::future::Future;
use std::pin::Pin;

use crate::harness::{AsrResult, AsrStream};

type NextResult<'a> = Pin<Box<dyn Future<Output = Option<AsrResult>> + Send + 'a>>;

/// Reads an [`AsrStream`] one result at a time.
pub(crate) struct AiSpeech<'a> {
    stream: &'a dyn AsrStream,
    /// The wait in progress. It outlives whatever else the attachment turns
    /// to: `AsrStream::next` is not documented as cancel safe, so dropping it
    /// could lose speech.
    pending: Option<NextResult<'a>>,
    /// A result, or the end of the stream, that came in while a reply was
    /// being prepared or played and is not yet handled.
    waiting: Option<Option<AsrResult>>,
}

impl<'a> AiSpeech<'a> {
    pub(crate) fn new(stream: &'a dyn AsrStream) -> Self {
        Self {
            stream,
            pending: None,
            waiting: None,
        }
    }

    /// Wait until a result is waiting, without handing it out. Pends forever
    /// once the stream has ended: that does not interrupt a reply. Cancel
    /// safe.
    pub(crate) async fn arrived(&mut self) {
        if self.waiting.is_none() {
            let next = self.receive().await;
            self.waiting = Some(next);
        }
        if matches!(self.waiting, Some(None)) {
            std::future::pending().await
        }
    }

    /// The next result, or `None` at the end of the stream. Cancel safe.
    pub(crate) async fn next(&mut self) -> Option<AsrResult> {
        match self.waiting.take() {
            Some(next) => next,
            None => self.receive().await,
        }
    }

    async fn receive(&mut self) -> Option<AsrResult> {
        let stream = self.stream;
        let next = self.pending.get_or_insert_with(|| stream.next()).await;
        self.pending = None;
        next
    }
}
