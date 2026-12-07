//! P6 — multi-adapter dispatch + tenant quota + capacity scheduler.

use rvoip_core::config::{Config, TenantQuotas};
use rvoip_core::conversation::ConversationPolicy;
use rvoip_core::error::RvoipError;
use rvoip_core::events::Event;
use rvoip_core::ids::TenantId;
use rvoip_core::orchestrator::Orchestrator;
use rvoip_core::session::SessionMedium;
use std::collections::HashMap;
use std::time::Duration;

#[tokio::test]
async fn tenant_quota_rejects_exceeding_start_session() {
    let orch = Orchestrator::new(Config::default());
    let tenant = TenantId::new();
    orch.set_tenant_quotas(
        tenant.clone(),
        TenantQuotas::default().with_max_concurrent_sessions(1),
    )
    .expect("set_tenant_quotas");

    let cid = orch
        .open_conversation(
            tenant.clone(),
            ConversationPolicy::default(),
            HashMap::new(),
        )
        .await
        .unwrap();
    // First session goes through; we have to join to make it Active.
    let sid = orch
        .start_session(cid.clone(), SessionMedium::Voice, vec![])
        .await
        .unwrap();
    orch.join_session(
        sid,
        rvoip_core::ids::ParticipantId::new(),
        rvoip_core::participant::ParticipantKind::Human,
        rvoip_core::participant::ParticipantRole::Customer,
    )
    .await
    .unwrap();

    // Second start_session must hit the quota.
    match orch.start_session(cid, SessionMedium::Voice, vec![]).await {
        Err(RvoipError::AdmissionRejected(_)) => {}
        other => panic!("expected AdmissionRejected, got {other:?}"),
    }
}

#[tokio::test]
async fn capacity_scheduler_emits_capacity_report() {
    let mut cfg = Config::default();
    cfg.capacity_report_interval = Some(Duration::from_millis(50));
    let orch = Orchestrator::new(cfg);
    let mut events = orch.subscribe_events();
    orch.spawn_capacity_scheduler();

    let ev = tokio::time::timeout(Duration::from_millis(500), async {
        loop {
            if let Ok(Event::CapacityReport { .. }) = events.recv().await {
                return Ok::<(), ()>(());
            }
        }
    })
    .await;
    assert!(ev.is_ok(), "CapacityReport should fire within 500ms");
}

async fn tenant_conversation(
    quotas: TenantQuotas,
) -> (
    std::sync::Arc<Orchestrator>,
    TenantId,
    rvoip_core::ids::ConversationId,
) {
    let orch = Orchestrator::new(Config::default());
    let tenant = TenantId::new();
    orch.set_tenant_quotas(tenant.clone(), quotas)
        .expect("set_tenant_quotas");
    let cid = orch
        .open_conversation(
            tenant.clone(),
            ConversationPolicy::default(),
            HashMap::new(),
        )
        .await
        .unwrap();
    (orch, tenant, cid)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn concurrent_session_starts_never_exceed_the_tenant_limit() {
    const LIMIT: usize = 3;
    const STARTERS: usize = 64;
    for _round in 0..20 {
        let (orch, tenant, cid) =
            tenant_conversation(TenantQuotas::default().with_max_concurrent_sessions(LIMIT)).await;
        let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(STARTERS));
        let mut tasks = Vec::new();
        for _ in 0..STARTERS {
            let orch = orch.clone();
            let cid = cid.clone();
            let barrier = barrier.clone();
            tasks.push(tokio::spawn(async move {
                barrier.wait().await;
                orch.start_session(cid, SessionMedium::Voice, vec![]).await
            }));
        }
        let mut admitted = 0;
        for task in tasks {
            match task.await.unwrap() {
                Ok(_) => admitted += 1,
                Err(RvoipError::AdmissionRejected(_)) => {}
                Err(other) => panic!("unexpected start_session error: {other:?}"),
            }
        }
        assert_eq!(admitted, LIMIT, "exactly the limit is admitted");
        let usage = orch.tenant_session_usage(&tenant);
        assert_eq!(usage.configured, Some(LIMIT));
        assert_eq!(usage.in_use, LIMIT);
        assert_eq!(usage.available, Some(0));
    }
}

#[tokio::test]
async fn initiating_sessions_consume_quota_and_ending_returns_it_once() {
    let (orch, tenant, cid) =
        tenant_conversation(TenantQuotas::default().with_max_concurrent_sessions(1)).await;
    // Never joined: the Session stays Initiating and still holds its slot.
    let first = orch
        .start_session(cid.clone(), SessionMedium::Voice, vec![])
        .await
        .unwrap();
    assert!(matches!(
        orch.start_session(cid.clone(), SessionMedium::Voice, vec![])
            .await,
        Err(RvoipError::AdmissionRejected(_))
    ));

    // Duplicate ends release the slot exactly once.
    let end = rvoip_core::adapter::EndReason::Normal;
    orch.end_session(first.clone(), end.clone()).await.unwrap();
    orch.end_session(first, end.clone()).await.unwrap();
    assert_eq!(orch.tenant_session_usage(&tenant).in_use, 0);

    let second = orch
        .start_session(cid.clone(), SessionMedium::Voice, vec![])
        .await
        .unwrap();
    assert!(
        orch.start_session(cid.clone(), SessionMedium::Voice, vec![])
            .await
            .is_err(),
        "a duplicate end must not hand out an extra slot"
    );
    orch.end_session(second, end).await.unwrap();
    let usage = orch.tenant_session_usage(&tenant);
    assert_eq!((usage.in_use, usage.available), (0, Some(1)));
}

#[tokio::test]
async fn lowering_the_session_limit_defers_to_live_sessions() {
    let (orch, tenant, cid) =
        tenant_conversation(TenantQuotas::default().with_max_concurrent_sessions(2)).await;
    let a = orch
        .start_session(cid.clone(), SessionMedium::Voice, vec![])
        .await
        .unwrap();
    let b = orch
        .start_session(cid.clone(), SessionMedium::Voice, vec![])
        .await
        .unwrap();

    // Reapplying the same limit changes nothing.
    orch.set_tenant_quotas(
        tenant.clone(),
        TenantQuotas::default().with_max_concurrent_sessions(2),
    )
    .unwrap();
    assert_eq!(orch.tenant_session_usage(&tenant).available, Some(0));

    // Lowering below the live count is accepted; live Sessions keep running
    // and new starts wait until usage drops under the new limit.
    orch.set_tenant_quotas(
        tenant.clone(),
        TenantQuotas::default().with_max_concurrent_sessions(1),
    )
    .unwrap();
    let usage = orch.tenant_session_usage(&tenant);
    assert_eq!(
        (usage.configured, usage.in_use, usage.available),
        (Some(1), 2, Some(0))
    );
    let end = rvoip_core::adapter::EndReason::Normal;
    orch.end_session(a, end.clone()).await.unwrap();
    assert!(orch
        .start_session(cid.clone(), SessionMedium::Voice, vec![])
        .await
        .is_err());
    orch.end_session(b, end).await.unwrap();
    orch.start_session(cid.clone(), SessionMedium::Voice, vec![])
        .await
        .expect("admitted once usage is under the lowered limit");

    // Without a limit, Sessions are still counted.
    orch.set_tenant_quotas(tenant.clone(), TenantQuotas::default())
        .unwrap();
    let usage = orch.tenant_session_usage(&tenant);
    assert_eq!(
        (usage.configured, usage.in_use, usage.available),
        (None, 1, None)
    );
}
