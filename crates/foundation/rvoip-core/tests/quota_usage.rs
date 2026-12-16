//! Configured / in-use / available reports for the recording and AI quotas.

#[path = "support/ai_providers.rs"]
mod ai_providers;

use ai_providers::RegisterAiProviders as _;
use rvoip_testkit::accepted_inbound_call;

use rvoip_core::commands::{AiAttachOptions, AttachmentRef, RecordingTarget};
use rvoip_core::config::{QuotaUsage, TenantQuotas};
use rvoip_core::ids::TenantId;
use rvoip_harness::VecRecordingSink;
use std::sync::Arc;

fn usage(configured: Option<usize>, in_use: usize, available: Option<usize>) -> QuotaUsage {
    let mut usage = QuotaUsage::default();
    usage.configured = configured;
    usage.in_use = in_use;
    usage.available = available;
    usage
}

fn recordings(max: usize) -> TenantQuotas {
    TenantQuotas::default().with_max_concurrent_recordings(max)
}

fn ai_sessions(max: usize) -> TenantQuotas {
    TenantQuotas::default().with_max_concurrent_ai_sessions(max)
}

#[tokio::test]
async fn recording_usage_moves_on_start_stop_and_resize() {
    let call = accepted_inbound_call(Some(recordings(2))).await;
    let orch = &call.orch;
    orch.register_recording_sink("rec", Arc::new(VecRecordingSink::new("memory:rec/quota")));
    assert_eq!(
        orch.tenant_recording_usage(&call.tenant),
        usage(Some(2), 0, Some(2))
    );

    let target = || RecordingTarget::Connection(call.connection_id.clone());
    let first = orch.start_recording(target(), "rec").await.unwrap();
    assert_eq!(
        orch.tenant_recording_usage(&call.tenant),
        usage(Some(2), 1, Some(1))
    );
    let second = orch.start_recording(target(), "rec").await.unwrap();
    assert_eq!(
        orch.tenant_recording_usage(&call.tenant),
        usage(Some(2), 2, Some(0))
    );
    assert!(orch.start_recording(target(), "rec").await.is_err());
    assert_eq!(
        orch.tenant_recording_usage(&call.tenant),
        usage(Some(2), 2, Some(0)),
        "a rejected start takes no slot"
    );

    // Raising the limit adds capacity while slots are held.
    orch.set_tenant_quotas(call.tenant.clone(), recordings(3))
        .unwrap();
    assert_eq!(
        orch.tenant_recording_usage(&call.tenant),
        usage(Some(3), 2, Some(1))
    );
    // Lowering it while slots are held is refused and changes nothing.
    assert!(orch
        .set_tenant_quotas(call.tenant.clone(), recordings(1))
        .is_err());
    assert_eq!(
        orch.tenant_recording_usage(&call.tenant),
        usage(Some(3), 2, Some(1))
    );

    orch.stop_recording(first).await.unwrap();
    assert_eq!(
        orch.tenant_recording_usage(&call.tenant),
        usage(Some(3), 1, Some(2))
    );
    orch.stop_recording(second).await.unwrap();
    assert_eq!(
        orch.tenant_recording_usage(&call.tenant),
        usage(Some(3), 0, Some(3))
    );

    // Once drained, the limit can be lowered.
    orch.set_tenant_quotas(call.tenant.clone(), recordings(1))
        .unwrap();
    assert_eq!(
        orch.tenant_recording_usage(&call.tenant),
        usage(Some(1), 0, Some(1))
    );
    let report = orch.tenant_quota_usage(&call.tenant);
    assert_eq!(report.recordings, usage(Some(1), 0, Some(1)));
    assert_eq!(report.ai_sessions, usage(None, 0, None));
    assert_eq!(report.sessions, orch.tenant_session_usage(&call.tenant));
}

#[tokio::test]
async fn unlimited_recording_usage_counts_live_recordings() {
    let call = accepted_inbound_call(None).await;
    let orch = &call.orch;
    orch.register_recording_sink("rec", Arc::new(VecRecordingSink::new("memory:rec/open")));
    let rid = orch
        .start_recording(
            RecordingTarget::Connection(call.connection_id.clone()),
            "rec",
        )
        .await
        .unwrap();
    assert_eq!(
        orch.tenant_recording_usage(&call.tenant),
        usage(None, 1, None)
    );
    assert_eq!(
        orch.tenant_recording_usage(&TenantId::new()),
        usage(None, 0, None),
        "another tenant's recordings are not counted"
    );
    orch.stop_recording(rid).await.unwrap();
    assert_eq!(
        orch.tenant_recording_usage(&call.tenant),
        usage(None, 0, None)
    );
}

#[tokio::test]
async fn ai_usage_moves_on_attach_detach_and_resize() {
    let call = accepted_inbound_call(Some(ai_sessions(1))).await;
    call.register_ai_providers();
    let orch = &call.orch;
    assert_eq!(
        orch.tenant_ai_usage(&call.tenant),
        usage(Some(1), 0, Some(1))
    );

    let first = orch
        .attach_ai(call.connection_id.clone(), AiAttachOptions::new("test"))
        .await
        .unwrap();
    assert_eq!(
        orch.tenant_ai_usage(&call.tenant),
        usage(Some(1), 1, Some(0))
    );
    assert!(orch
        .attach_ai(call.connection_id.clone(), AiAttachOptions::new("test"))
        .await
        .is_err());
    assert_eq!(
        orch.tenant_ai_usage(&call.tenant),
        usage(Some(1), 1, Some(0))
    );

    orch.set_tenant_quotas(call.tenant.clone(), ai_sessions(2))
        .unwrap();
    assert_eq!(
        orch.tenant_ai_usage(&call.tenant),
        usage(Some(2), 1, Some(1))
    );
    let second = orch
        .attach_ai(call.connection_id.clone(), AiAttachOptions::new("test"))
        .await
        .unwrap();
    assert_eq!(
        orch.tenant_ai_usage(&call.tenant),
        usage(Some(2), 2, Some(0))
    );

    // `detach` returns after provider teardown, so the slot is back.
    orch.detach(AttachmentRef::Ai(first)).await.unwrap();
    assert_eq!(
        orch.tenant_ai_usage(&call.tenant),
        usage(Some(2), 1, Some(1))
    );
    orch.detach(AttachmentRef::Ai(second)).await.unwrap();
    assert_eq!(
        orch.tenant_ai_usage(&call.tenant),
        usage(Some(2), 0, Some(2))
    );

    // Removing the limit reports the tenant as unlimited.
    orch.set_tenant_quotas(call.tenant.clone(), TenantQuotas::default())
        .unwrap();
    assert_eq!(orch.tenant_ai_usage(&call.tenant), usage(None, 0, None));
}

#[tokio::test]
async fn unlimited_ai_usage_counts_live_attachments() {
    let call = accepted_inbound_call(None).await;
    call.register_ai_providers();
    let orch = &call.orch;
    let aid = orch
        .attach_ai(call.connection_id.clone(), AiAttachOptions::new("test"))
        .await
        .unwrap();
    assert_eq!(orch.tenant_ai_usage(&call.tenant), usage(None, 1, None));
    orch.detach(AttachmentRef::Ai(aid)).await.unwrap();
    assert_eq!(orch.tenant_ai_usage(&call.tenant), usage(None, 0, None));
}
