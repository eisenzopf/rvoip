use super::auth_boundary_tests::write_test_certificate;
use super::*;
use rvoip_sip_core::builder::SimpleRequestBuilder;
use rvoip_sip_core::types::{Response, TypedHeader};
use rvoip_sip_core::{Message, Method, Request, StatusCode};
use rvoip_sip_policy::{PolicyEngine, PolicyPack, Rule, RuleCondition, Stage};
use std::sync::atomic::AtomicUsize;

const PRODUCT: &str = "fixture-sip-policy-agent";
const READ_BUDGET: Duration = Duration::from_millis(250);
const TEST_TIMEOUT: Duration = Duration::from_secs(3);

fn options(id: &str, product: &str) -> Request {
    SimpleRequestBuilder::new(Method::Options, "sips:service@localhost")
        .unwrap()
        .from("caller", "sips:caller@localhost", Some("fixture-caller"))
        .to("service", "sips:service@localhost", Some("fixture-service"))
        .via("localhost", "TLS", Some("z9hG4bK-policy-writer"))
        .call_id(id)
        .cseq(1)
        .header(TypedHeader::UserAgent(vec![product.into()]))
        .build()
}

#[tokio::test]
async fn policy_and_legacy_hook_do_not_stall_reads_behind_a_full_tls_writer() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let condition = RuleCondition::UserAgentProduct {
            product: PRODUCT.into(),
            version: None,
        };
        let engine = Arc::new(
            PolicyEngine::compile(PolicyPack::single(
                1,
                Rule::new("fixture.writer", Stage::Ingress, condition),
            ))
            .unwrap(),
        );
        let policy = crate::IngressPolicy::new(engine, "fixture-tls");
        let legacy_calls = Arc::new(AtomicUsize::new(0));
        let calls = Arc::clone(&legacy_calls);
        let hook = IngressAdmissionHook::new(move |message, _| {
            calls.fetch_add(1, Ordering::Relaxed);
            let Message::Request(request) = message else {
                return IngressVerdict::Pass;
            };
            if request
                .call_id()
                .is_some_and(|id| id.as_str() == "fixture-legacy-reply")
            {
                let response = Response::from_request(StatusCode::ServiceUnavailable, request);
                return IngressVerdict::Respond(Message::Response(response).to_bytes().into());
            }
            IngressVerdict::Pass
        });
        let flow = TlsFlowConfig::default()
            .with_ingress_admission(hook)
            .with_ingress_policy(policy.clone());
        let (_directory, certificate, key) = write_test_certificate();
        let client_config = TlsClientConfig {
            extra_ca_path: Some(certificate.clone()),
            ..Default::default()
        };
        let address = "127.0.0.1:0".parse().unwrap();
        let (server, mut events) = TlsTransport::bind_with_role_and_flow_config(
            address,
            &certificate,
            &key,
            None,
            None,
            client_config.clone(),
            Default::default(),
            TlsRole::ServerOnly,
            HandshakeAdmissionConfig::new(TEST_TIMEOUT, 2),
            flow,
        )
        .await
        .unwrap();
        let (healthy, _events) = TlsTransport::client_only(address, None, client_config)
            .await
            .unwrap();
        let server_addr = server.local_addr().unwrap();
        healthy.connect(server_addr).await.unwrap();

        // The fixture drives the real established-flow reader and writer tasks over a
        // bounded in-memory stream. This makes queue saturation deterministic while a
        // separate, authenticated TLS peer uses the same listener and event lane.
        let (stream, mut pressured) = tokio::io::duplex(2048);
        let remote = "127.0.0.1:9".parse().unwrap();
        let key = TlsConnectionKey::inbound(remote, server_addr, next_trust_context());
        let (registered, registration) = tokio::sync::oneshot::channel();
        let mut lifecycle = server.lifecycle;
        lifecycle.writer_queue_capacity = 1;
        let established = server
            .inbound_established
            .clone()
            .try_acquire_owned()
            .unwrap();
        server
            .tasks
            .spawn(TlsTransport::handle_connection(
                stream,
                key.clone(),
                server_addr,
                server.connections.clone(),
                server.event_tx.clone().unwrap(),
                server.control_event_tx.clone().unwrap(),
                None,
                Arc::downgrade(&server.tasks),
                server
                    .next_connection_generation
                    .fetch_add(1, Ordering::Relaxed),
                next_transport_flow_id(),
                Some(registered),
                lifecycle,
                established,
                tokio::time::Instant::now() + TEST_TIMEOUT,
                None,
                server.flow.clone(),
            ))
            .await
            .expect("start established receive driver");
        registration.await.unwrap();
        let writer = server
            .connections
            .lock()
            .await
            .get(&key)
            .unwrap()
            .sender
            .clone();
        let mut padding = Response::from_request(
            StatusCode::Ok,
            &options("fixture-padding", "ordinary-fixture"),
        );
        padding.body = Bytes::from(vec![b'x'; 4096]);
        let padding = Bytes::from(Message::Response(padding).to_bytes());
        writer.send(padding.clone()).await.unwrap();
        // Reserving the only slot waits for the writer to take the first response.
        // The unpolled output peer then holds that larger response in flight.
        writer.reserve().await.unwrap().send(padding);
        assert_eq!(writer.capacity(), 0);

        let batch: Vec<_> = [
            options("fixture-discarded", PRODUCT),
            options("fixture-legacy-reply", "ordinary-fixture"),
            options("fixture-same-flow", "ordinary-fixture"),
        ]
        .into_iter()
        .flat_map(|request| Message::Request(request).to_bytes())
        .collect();
        let started = tokio::time::Instant::now();
        tokio::time::timeout(READ_BUDGET, async {
            pressured.write_all(&batch).await.unwrap();
            healthy
                .send_message(
                    Message::Request(options("fixture-healthy-tls", "ordinary-fixture")),
                    server_addr,
                )
                .await
                .unwrap();
            let mut delivered = Vec::new();
            for _ in 0..2 {
                let event = events
                    .recv()
                    .await
                    .expect("active TLS transport event lane");
                let TransportEvent::MessageReceived {
                    message: Message::Request(request),
                    source,
                    ..
                } = event
                else {
                    panic!("expected two permitted SIP deliveries, got {event:?}");
                };
                delivered.push((
                    request.call_id().unwrap().as_str().to_owned(),
                    source == remote,
                ));
            }
            delivered.sort();
            assert_eq!(
                delivered,
                [
                    ("fixture-healthy-tls".to_string(), false),
                    ("fixture-same-flow".to_string(), true)
                ]
            );
        })
        .await
        .expect("same-flow and independent TLS reads stayed inside the fixture budget");
        let elapsed = started.elapsed();
        assert!(elapsed < READ_BUDGET);
        eprintln!(
            "TLS event delivery with a full writer queue took {elapsed:?} within {READ_BUDGET:?}"
        );
        assert_eq!(writer.capacity(), 0);
        assert_eq!(policy.stats().evaluated, 4);
        assert_eq!(policy.stats().discarded, 1);
        assert_eq!(legacy_calls.load(Ordering::Relaxed), 3);
        let stats = server.flow_stats();
        assert_eq!(stats.ingress_responded, 0);
        assert_eq!(stats.ingress_responses_dropped, 1);
        assert!(
            tokio::time::timeout(Duration::from_millis(40), events.recv())
                .await
                .is_err()
        );
        drop(pressured);
        healthy.close().await.unwrap();
        server.close().await.unwrap();
    })
    .await
    .expect("TLS writer pressure fixture finished");
}
