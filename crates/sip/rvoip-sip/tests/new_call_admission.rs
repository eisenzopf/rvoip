//! `Config::sip_new_call_admission` and
//! `Config::server_call_admission_early_reject` reach the SIP transaction
//! layer: rejected INVITEs get a stateless 503 before any session exists.
use rvoip_sip::api::unified::{Config, SipTlsMode, UnifiedCoordinator};
use rvoip_sip_dialog::transaction::{
    AdmissionLevel, AdmissionMode, NewCallAdmissionConfig, NewCallRateLimit,
};
use std::{net::SocketAddr, time::Duration};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UdpSocket;

const DEADLINE: Duration = Duration::from_secs(10);
const OVERLOAD_TAG: &str = "tag=rvoip-ovl-";

#[path = "support/free_port.rs"]
mod free_port;

use free_port::{probe_udp_port, retry_address_in_use, start_with_tls_connection};

fn invite(transport: &str, target: SocketAddr, local: SocketAddr, call_id: &str) -> String {
    let scheme = if transport == "TLS" { "sips" } else { "sip" };
    format!(
        "INVITE {scheme}:appliance@{target} SIP/2.0\r\n\
         Via: SIP/2.0/{transport} {local};branch=z9hG4bK-{call_id}\r\n\
         Max-Forwards: 70\r\n\
         From: <{scheme}:caller@{local}>;tag=caller-{call_id}\r\n\
         To: <{scheme}:appliance@{target}>\r\n\
         Contact: <{scheme}:caller@{local}>\r\n\
         Call-ID: {call_id}\r\n\
         CSeq: 1 INVITE\r\n\
         Content-Length: 0\r\n\r\n"
    )
}

fn ack(
    transport: &str,
    target: SocketAddr,
    local: SocketAddr,
    call_id: &str,
    rejection: &str,
) -> String {
    let scheme = if transport == "TLS" { "sips" } else { "sip" };
    let to = header(rejection, "To").expect("503 To header");
    format!(
        "ACK {scheme}:appliance@{target} SIP/2.0\r\n\
         Via: SIP/2.0/{transport} {local};branch=z9hG4bK-{call_id}\r\n\
         Max-Forwards: 70\r\n\
         From: <{scheme}:caller@{local}>;tag=caller-{call_id}\r\n\
         To: {to}\r\n\
         Call-ID: {call_id}\r\n\
         CSeq: 1 ACK\r\n\
         Content-Length: 0\r\n\r\n"
    )
}

fn header<'a>(message: &'a str, name: &str) -> Option<&'a str> {
    message.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.trim()
            .eq_ignore_ascii_case(name)
            .then_some(value.trim())
    })
}

async fn recv_final(socket: &UdpSocket) -> String {
    tokio::time::timeout(DEADLINE, async {
        let mut bytes = vec![0; 8192];
        loop {
            let (count, _) = socket.recv_from(&mut bytes).await.unwrap();
            let text = String::from_utf8_lossy(&bytes[..count]).into_owned();
            if !text.starts_with("SIP/2.0 1") {
                return text;
            }
        }
    })
    .await
    .expect("final response deadline")
}

async fn wait_for(mut condition: impl FnMut() -> bool) {
    tokio::time::timeout(DEADLINE, async {
        while !condition() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("condition deadline");
}

#[test]
fn new_call_admission_and_early_reject_default_off_and_are_configurable() {
    let config = Config::local("alice", 5060);
    assert_eq!(config.sip_new_call_admission.mode, AdmissionMode::Off);
    assert_eq!(config.sip_new_call_admission.rate_limit, None);
    assert!(!config.server_call_admission_early_reject);

    let tuned = Config::local("alice", 5060)
        .with_sip_new_call_admission(
            NewCallAdmissionConfig::new(AdmissionMode::Enforce)
                .with_rate_limit(NewCallRateLimit::new(250.0, 50.0)),
        )
        .with_server_call_admission_early_reject(true);
    assert_eq!(tuned.sip_new_call_admission.mode, AdmissionMode::Enforce);
    assert_eq!(
        tuned.sip_new_call_admission.rate_limit,
        Some(NewCallRateLimit::new(250.0, 50.0))
    );
    assert!(tuned.server_call_admission_early_reject);
    let debug = format!("{tuned:?}");
    assert!(debug.contains("sip_new_call_admission"));
    assert!(debug.contains("server_call_admission_early_reject"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn udp_invite_rejected_by_the_gate_gets_a_stateless_503_and_its_ack_is_absorbed() {
    let (coordinator, sip_port) = retry_address_in_use("UDP appliance", || {
        let sip_port = probe_udp_port();
        let config = Config::local("appliance", sip_port)
            .with_sip_new_call_admission(NewCallAdmissionConfig::new(AdmissionMode::Enforce));
        async move {
            Box::pin(UnifiedCoordinator::new(config))
                .await
                .map(|coordinator| (coordinator, sip_port))
        }
    })
    .await;
    let gate = coordinator.new_call_admission();
    assert_eq!(gate.mode(), AdmissionMode::Enforce);
    gate.set_level(AdmissionLevel::closed(Some(6)));

    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let local = socket.local_addr().unwrap();
    let target: SocketAddr = ([127, 0, 0, 1], sip_port).into();
    let call_id = format!("admission-udp-{sip_port}");
    socket
        .send_to(invite("UDP", target, local, &call_id).as_bytes(), target)
        .await
        .unwrap();
    let rejection = recv_final(&socket).await;
    assert!(rejection.starts_with("SIP/2.0 503"), "{rejection}");
    assert_eq!(header(&rejection, "Retry-After"), Some("6"), "{rejection}");
    assert!(rejection.contains(OVERLOAD_TAG), "{rejection}");
    assert!(rejection.contains(&call_id), "{rejection}");

    socket
        .send_to(
            ack("UDP", target, local, &call_id, &rejection).as_bytes(),
            target,
        )
        .await
        .unwrap();
    wait_for(|| gate.stats().acks_absorbed == 1).await;
    let stats = gate.stats();
    assert_eq!(stats.rejected, 1);
    assert_eq!(stats.tls_ingress_rejected, 0);
    assert!(!stats.tls_ingress_attached);

    coordinator.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tls_invite_is_rejected_on_the_connection_reader() {
    let directory = tempfile::tempdir().unwrap();
    let identity = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let cert = directory.path().join("cert.pem");
    let key = directory.path().join("key.pem");
    std::fs::write(&cert, identity.cert.pem()).unwrap();
    std::fs::write(&key, identity.signing_key.serialize_pem()).unwrap();

    let (coordinator, mut stream, tls_port) =
        start_with_tls_connection("TLS appliance", identity.cert.der().clone(), |tls_port| {
            let mut config = Config::local("appliance", probe_udp_port());
            config.sip_tls_mode = SipTlsMode::ClientAndServer;
            config.tls_bind_addr = Some(([127, 0, 0, 1], tls_port).into());
            config.tls_cert_path = Some(cert.clone());
            config.tls_key_path = Some(key.clone());
            config.with_sip_new_call_admission(NewCallAdmissionConfig::new(AdmissionMode::Enforce))
        })
        .await;
    let local = stream.get_ref().0.local_addr().unwrap();
    let gate = coordinator.new_call_admission();
    assert!(gate.stats().tls_ingress_attached);
    gate.set_level(AdmissionLevel::closed(Some(8)));

    let target: SocketAddr = ([127, 0, 0, 1], tls_port).into();
    let call_id = format!("admission-tls-{tls_port}");
    stream
        .write_all(invite("TLS", target, local, &call_id).as_bytes())
        .await
        .unwrap();
    let rejection = tokio::time::timeout(DEADLINE, async {
        let mut text = String::new();
        let mut bytes = vec![0; 8192];
        loop {
            let count = stream.read(&mut bytes).await.unwrap();
            assert!(count > 0, "signaling connection closed");
            text.push_str(std::str::from_utf8(&bytes[..count]).unwrap());
            if text.contains("\r\n\r\n") {
                return text;
            }
        }
    })
    .await
    .expect("503 deadline");
    assert!(rejection.starts_with("SIP/2.0 503"), "{rejection}");
    assert_eq!(header(&rejection, "Retry-After"), Some("8"), "{rejection}");
    assert!(rejection.contains(OVERLOAD_TAG), "{rejection}");

    stream
        .write_all(ack("TLS", target, local, &call_id, &rejection).as_bytes())
        .await
        .unwrap();
    wait_for(|| gate.stats().acks_absorbed == 1).await;
    let stats = gate.stats();
    assert_eq!(stats.tls_ingress_rejected, 1);
    assert_eq!(stats.rejected, 1);
    assert_eq!(stats.decisions, 1, "a TLS INVITE is decided once");

    coordinator.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn early_reject_answers_invites_at_the_admission_limit_statelessly() {
    let (coordinator, sip_port) = retry_address_in_use("early-reject appliance", || {
        let sip_port = probe_udp_port();
        let config = Config::local("appliance", sip_port)
            .with_server_call_admission_limit(1)
            .with_server_overload_retry_after_secs(5)
            .with_server_call_admission_early_reject(true);
        async move {
            Box::pin(UnifiedCoordinator::new(config))
                .await
                .map(|coordinator| (coordinator, sip_port))
        }
    })
    .await;
    assert_eq!(
        coordinator.new_call_admission().mode(),
        AdmissionMode::Off,
        "the slot cap does not need the gate"
    );

    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let local = socket.local_addr().unwrap();
    let target: SocketAddr = ([127, 0, 0, 1], sip_port).into();

    // The first call occupies the only slot; the application never answers.
    socket
        .send_to(
            invite(
                "UDP",
                target,
                local,
                &format!("early-reject-held-{sip_port}"),
            )
            .as_bytes(),
            target,
        )
        .await
        .unwrap();

    tokio::time::timeout(DEADLINE, async {
        while coordinator.list_sessions().await.is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the held call creates its session");

    // With the only slot taken, the next new INVITE is refused statelessly.
    let call_id = format!("early-reject-{sip_port}");
    socket
        .send_to(invite("UDP", target, local, &call_id).as_bytes(), target)
        .await
        .unwrap();
    let rejection = tokio::time::timeout(DEADLINE, async {
        loop {
            let response = recv_final(&socket).await;
            if response.contains(&call_id) {
                return response;
            }
        }
    })
    .await
    .expect("rejection deadline");
    assert!(rejection.starts_with("SIP/2.0 503"), "{rejection}");
    assert!(
        rejection.contains(OVERLOAD_TAG),
        "the 503 must come from the transaction layer: {rejection}"
    );
    assert_eq!(header(&rejection, "Retry-After"), Some("5"), "{rejection}");
    assert!(
        coordinator
            .sip_slot_cleanup_stats()
            .new_invite_capacity_rejections
            >= 1
    );

    coordinator.shutdown();
}

#[cfg(feature = "sip-policy")]
mod policy_composition {
    use super::*;
    use rvoip_sip::policy::{PolicyEngine, PolicyPack, Rule, RuleCondition, Stage, SCHEMA_VERSION};
    use rvoip_sip::{CallId, CallState, Event, EventReceiver, IngressPolicy};
    use rvoip_sip_core::builder::SimpleResponseBuilder;
    use rvoip_sip_core::{Request, StatusCode};
    use rvoip_sip_dialog::transaction::transport::{TransportManager, TransportManagerConfig};
    use rvoip_sip_dialog::transaction::{TransactionEvent, TransactionKey, TransactionManager};
    use rvoip_sip_transport::transport::TransportType;
    use std::sync::Arc;
    use tokio::sync::mpsc;
    use tokio::time::{sleep, timeout};

    const POLICY_PRODUCT: &str = "AdmissionFixture";
    const QUIET: Duration = Duration::from_millis(80);

    fn policy() -> IngressPolicy {
        let rule = Rule::new(
            "test.product",
            Stage::Ingress,
            RuleCondition::UserAgentProduct {
                product: POLICY_PRODUCT.to_owned(),
                version: None,
            },
        );
        let engine = PolicyEngine::compile(PolicyPack::new(SCHEMA_VERSION, 1, vec![rule])).unwrap();
        IngressPolicy::new(Arc::new(engine), "admission-fixture")
    }

    async fn next_invite(
        events: &mut mpsc::Receiver<TransactionEvent>,
    ) -> (TransactionKey, Request) {
        loop {
            let event = events.recv().await.expect("transaction event lane closed");
            if let TransactionEvent::InviteRequest {
                transaction_id,
                request,
                ..
            } = event
            {
                return (transaction_id, request);
            }
        }
    }

    async fn ringing(socket: &UdpSocket, call_id: &str) -> String {
        timeout(DEADLINE, async {
            let mut bytes = [0; 4096];
            loop {
                let len = socket.recv(&mut bytes).await.unwrap();
                let text = String::from_utf8(bytes[..len].to_vec()).unwrap();
                if text.starts_with("SIP/2.0 180") && header(&text, "Call-ID") == Some(call_id) {
                    return text;
                }
            }
        })
        .await
        .expect("the INVITE transaction did not send 180")
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn three_udp_packets_create_one_invite_transaction_and_replay_its_response() {
        let bind = SocketAddr::from(([127, 0, 0, 1], 0));
        let policy = policy();
        let (manager, transport_events) = TransportManager::new(TransportManagerConfig {
            bind_addresses: vec![bind],
            enable_tcp: false,
            enable_ws: false,
            new_call_admission: NewCallAdmissionConfig::new(AdmissionMode::Enforce),
            ..TransportManagerConfig::default()
        })
        .await
        .unwrap();
        let mut manager = manager.with_ingress_policy(TransportType::Udp, bind, policy.clone());
        manager.initialize().await.unwrap();
        let target = manager
            .default_transport()
            .await
            .unwrap()
            .local_addr()
            .unwrap();
        let gate = manager.new_call_admission();
        let (transactions, mut events) =
            TransactionManager::with_transport_manager(manager, transport_events, Some(16))
                .await
                .unwrap();
        let socket = UdpSocket::bind(bind).await.unwrap();
        socket.connect(target).await.unwrap();
        let local = socket.local_addr().unwrap();

        let discarded = invite("UDP", target, local, "policy-discarded").replace(
            "Content-Length: 0",
            &format!("User-Agent: {POLICY_PRODUCT}\r\nContent-Length: 0"),
        );
        socket.send(discarded.as_bytes()).await.unwrap();
        wait_for(|| policy.stats().discarded == 1).await;
        assert_eq!(gate.stats().invite_packets, 0);
        assert_eq!(gate.stats().invite_transactions, 0);
        assert_eq!(gate.stats().decisions, 0);
        assert_eq!(transactions.retention_counts().server_transactions, 0);
        let mut bytes = [0; 4096];
        assert!(timeout(QUIET, socket.recv(&mut bytes)).await.is_err());

        let wire = invite("UDP", target, local, "repeated-admitted");
        socket.send(wire.as_bytes()).await.unwrap();
        let (id, request) = timeout(DEADLINE, next_invite(&mut events))
            .await
            .expect("first INVITE did not produce a transaction");
        assert_eq!(request.call_id().unwrap().value(), "repeated-admitted");
        let response =
            SimpleResponseBuilder::response_from_request(&request, StatusCode::Ringing, None)
                .build();
        transactions.send_response(&id, response).await.unwrap();
        let first = ringing(&socket, "repeated-admitted").await;

        for _ in 0..2 {
            socket.send(wire.as_bytes()).await.unwrap();
            let replay = ringing(&socket, "repeated-admitted").await;
            assert_eq!(replay, first, "the transaction replays its original 180");
        }
        assert!(timeout(QUIET, next_invite(&mut events)).await.is_err());
        let after_repeats = gate.stats();
        assert_eq!(after_repeats.invite_packets, 3);
        assert_eq!(after_repeats.invite_transactions, 1);
        assert_eq!(after_repeats.decisions, 1);
        assert_eq!(transactions.retention_counts().server_transactions, 1);

        let distinct = invite("UDP", target, local, "distinct-admitted");
        socket.send(distinct.as_bytes()).await.unwrap();
        let (distinct_id, request) = timeout(DEADLINE, next_invite(&mut events))
            .await
            .expect("distinct INVITE did not produce a transaction");
        assert_ne!(distinct_id, id);
        assert_eq!(request.call_id().unwrap().value(), "distinct-admitted");
        assert_eq!(transactions.retention_counts().server_transactions, 2);
        assert_eq!(gate.stats().invite_packets, 4);
        assert_eq!(gate.stats().invite_transactions, 2);
        assert_eq!(gate.stats().decisions, 2);
        assert_eq!(gate.stats().rejected, 0);
        assert_eq!(policy.stats().evaluated, 5);
        assert_eq!(policy.stats().discarded, 1);
        transactions.shutdown().await;
    }

    async fn next_event(
        events: &mut EventReceiver,
        mut matches: impl FnMut(&Event) -> bool,
    ) -> Event {
        timeout(DEADLINE, async {
            loop {
                let event = events.next().await.expect("SIP event lane closed");
                if matches(&event) {
                    return event;
                }
            }
        })
        .await
        .expect("expected SIP lifecycle event")
    }

    async fn incoming(events: &mut EventReceiver) -> CallId {
        match next_event(events, |event| matches!(event, Event::IncomingCall { .. })).await {
            Event::IncomingCall { call_id, .. } => call_id,
            _ => unreachable!(),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dialog_controls_drain_during_shedding_and_recovery_admits_new_calls() {
        let policy = policy();
        let (server, port) = retry_address_in_use("admission server", || {
            let port = probe_udp_port();
            let server_config = Config::local("appliance", port)
                .with_signaling_only_media(4000)
                .with_auto_180_ringing(true)
                .with_sip_ingress_policy(policy.clone())
                .with_sip_new_call_admission(NewCallAdmissionConfig::new(AdmissionMode::Enforce));
            async move {
                Box::pin(UnifiedCoordinator::new(server_config))
                    .await
                    .map(|server| (server, port))
            }
        })
        .await;
        let caller = retry_address_in_use("admission caller", || {
            let config = Config::local("caller", probe_udp_port()).with_signaling_only_media(4002);
            Box::pin(UnifiedCoordinator::new(config))
        })
        .await;
        let mut server_events = server.events().await.unwrap();
        let gate = server.new_call_admission();
        let target = SocketAddr::from(([127, 0, 0, 1], port));
        let target_uri = format!("sip:appliance@{target}");

        let first = caller.invite(None, &target_uri).send().await.unwrap();
        let established = incoming(&mut server_events).await;
        server.accept(&established).send().await.unwrap();
        let active = caller
            .session(&first)
            .wait_for_answered(Some(DEADLINE))
            .await
            .unwrap();
        next_event(
            &mut server_events,
            |event| matches!(event, Event::CallEstablished { call_id } if call_id == &established),
        )
        .await;

        let pending = caller.invite(None, &target_uri).send().await.unwrap();
        let ringing = incoming(&mut server_events).await;
        timeout(DEADLINE, async {
            while caller.session(&pending).state().await.unwrap() != CallState::Ringing {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the second INVITE entered Ringing");

        gate.set_level(AdmissionLevel::closed(Some(6)));
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let local = socket.local_addr().unwrap();
        let wire = invite("UDP", target, local, "new-while-closed");
        socket.send_to(wire.as_bytes(), target).await.unwrap();
        let refusal = recv_final(&socket).await;
        assert!(refusal.starts_with("SIP/2.0 503"), "{refusal}");
        assert_eq!(header(&refusal, "Retry-After"), Some("6"));

        caller
            .session(&pending)
            .hangup_and_wait(Some(DEADLINE))
            .await
            .expect("matching CANCEL completed during shedding");
        next_event(
            &mut server_events,
            |event| matches!(event, Event::CallCancelled { call_id } if call_id == &ringing),
        )
        .await;
        active
            .hangup_and_wait(Some(DEADLINE))
            .await
            .expect("established BYE completed during shedding");
        next_event(
            &mut server_events,
            |event| matches!(event, Event::CallEnded { call_id, .. } if call_id == &established),
        )
        .await;
        timeout(DEADLINE, async {
            while !caller.list_sessions().await.is_empty()
                || !server.list_sessions().await.is_empty()
            {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("both peers drained their calls");
        assert!(gate.level().closed);
        assert_eq!(gate.stats().invite_transactions, 2);
        assert_eq!(gate.stats().decisions, 3);
        assert_eq!(gate.stats().rejected, 1);

        gate.set_level(AdmissionLevel::open());
        let (first_retry, second_retry) = tokio::try_join!(
            caller.invite(None, &target_uri).send(),
            caller.invite(None, &target_uri).send(),
        )
        .expect("recovery callers sent new INVITEs");
        let first_recovery = incoming(&mut server_events).await;
        let second_recovery = incoming(&mut server_events).await;
        assert_ne!(first_recovery, second_recovery);
        tokio::try_join!(
            server.accept(&first_recovery).send(),
            server.accept(&second_recovery).send(),
        )
        .expect("the recovered listener accepted both calls");

        let first_session = caller.session(&first_retry);
        let second_session = caller.session(&second_retry);
        let (first_active, second_active) = tokio::try_join!(
            first_session.wait_for_answered(Some(DEADLINE)),
            second_session.wait_for_answered(Some(DEADLINE)),
        )
        .expect("both recovery calls completed setup");
        tokio::try_join!(
            first_active.hangup_and_wait(Some(DEADLINE)),
            second_active.hangup_and_wait(Some(DEADLINE)),
        )
        .expect("both recovery calls completed teardown");
        timeout(DEADLINE, async {
            while !caller.list_sessions().await.is_empty()
                || !server.list_sessions().await.is_empty()
            {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("recovery calls drained from both peers");

        let recovered = gate.stats();
        assert_eq!(
            (
                recovered.invite_transactions,
                recovered.decisions,
                recovered.rejected
            ),
            (4, 5, 1)
        );
        assert_eq!(policy.stats().discarded, 0);
        caller.shutdown();
        server.shutdown();
    }
}
