//! AI providers that stay attached until detached, registered on a
//! testkit [`AcceptedCall`]'s orchestrator. Shared by the quota and AI
//! Participant tests; the call itself comes from `rvoip-testkit`.

use rvoip_core::error::Result as RvResult;
use rvoip_core::ids::ConnectionId;
use rvoip_core::stream::MediaFrame;
use rvoip_testkit::AcceptedCall;
use std::sync::Arc;

/// An ASR stream that never yields, so an AI attachment stays live until it
/// is detached.
struct PendingAsrStream;

#[async_trait::async_trait]
impl rvoip_harness::AsrStream for PendingAsrStream {
    async fn push(&self, _frame: MediaFrame) -> RvResult<()> {
        Ok(())
    }
    async fn next(&self) -> Option<rvoip_harness::AsrResult> {
        std::future::pending().await
    }
    async fn close(&self) -> RvResult<()> {
        Ok(())
    }
}

struct PendingAsrProvider;

#[async_trait::async_trait]
impl rvoip_harness::AsrProvider for PendingAsrProvider {
    async fn open_stream(
        &self,
        _connection_id: ConnectionId,
        _config: rvoip_harness::AsrConfig,
    ) -> RvResult<Box<dyn rvoip_harness::AsrStream>> {
        Ok(Box::new(PendingAsrStream))
    }
}

pub trait RegisterAiProviders {
    /// Register the providers an attach of the agent "test" resolves.
    fn register_ai_providers(&self);
}

impl RegisterAiProviders for AcceptedCall {
    fn register_ai_providers(&self) {
        self.orch
            .register_asr_provider("test", Arc::new(PendingAsrProvider));
        self.orch
            .register_tts_provider("test", Arc::new(rvoip_harness::NoOpTtsProvider));
        self.orch
            .register_dialog_provider("test", Arc::new(rvoip_harness::ListenOnlyDialog));
    }
}
