//! What a Session costs on the default path: open a Conversation, start a
//! Session, end it, close the Conversation. Shutdown drains and the Session
//! grace window are off by default and must add nothing measurable here;
//! the `grace window configured` case shows the cost lands only when the
//! window is turned on.
//!
//! Run with `cargo bench -p rvoip-core --bench session_lifecycle`.

use std::collections::HashMap;
use std::hint::black_box;
use std::sync::Arc;
use std::time::Duration;

use criterion::{criterion_group, criterion_main, Criterion};
use rvoip_core::adapter::EndReason;
use rvoip_core::config::Config;
use rvoip_core::conversation::ConversationPolicy;
use rvoip_core::ids::TenantId;
use rvoip_core::orchestrator::Orchestrator;
use rvoip_core::session::SessionMedium;

async fn one_session(orchestrator: &Arc<Orchestrator>, tenant: &TenantId) {
    let conversation = orchestrator
        .open_conversation(
            tenant.clone(),
            ConversationPolicy::default(),
            HashMap::new(),
        )
        .await
        .expect("open conversation");
    let session = orchestrator
        .start_session(conversation.clone(), SessionMedium::Voice, vec![])
        .await
        .expect("start session");
    orchestrator
        .end_session(black_box(session), EndReason::Normal)
        .await
        .expect("end session");
    orchestrator
        .close_conversation(conversation, true)
        .await
        .expect("close conversation");
}

fn session_lifecycle(c: &mut Criterion) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let mut group = c.benchmark_group("session_lifecycle");
    for (name, config) in [
        ("default config", Config::default()),
        (
            "grace window configured",
            Config::default().with_session_grace_period(Duration::from_secs(30)),
        ),
    ] {
        let orchestrator = runtime.block_on(async { Orchestrator::new(config) });
        let tenant = TenantId::new();
        group.bench_function(name, |b| {
            b.iter(|| runtime.block_on(one_session(&orchestrator, &tenant)));
        });
    }
    group.finish();
}

criterion_group!(benches, session_lifecycle);
criterion_main!(benches);
