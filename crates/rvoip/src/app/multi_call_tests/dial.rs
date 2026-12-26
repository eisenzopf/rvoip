//! Calls the app places.

use super::*;

/// What a phone does when it rings.
#[derive(Clone, Copy)]
enum Phone {
    Answers,
    Declines,
    Rings,
}

async fn phone(does: Phone) -> (Arc<UnifiedCoordinator>, String, tokio::task::JoinHandle<()>) {
    let (phone, addr) = sip_endpoint("bob").await;
    let ringing = Arc::clone(&phone);
    let task = tokio::spawn(async move {
        while let Some(call) = ringing.get_incoming_call().await {
            match does {
                Phone::Answers => ringing.accept_call(&call.session_id).await.expect("accept"),
                Phone::Declines => {
                    let _ = ringing
                        .reject(&call.session_id)
                        .with_status(603)
                        .send()
                        .await;
                }
                Phone::Rings => {}
            }
        }
    });
    (phone, format!("sip:bob@{addr}"), task)
}

async fn app(max_calls: usize) -> RvoipApp {
    builder()
        .sip(sip_callers())
        .max_calls(max_calls)
        .build()
        .await
        .expect("build SIP app")
}

#[tokio::test]
async fn an_answered_call_is_a_call_like_any_other() {
    let app = app(1).await;
    let mut events = app.subscribe_events();
    let (bob, uri, task) = phone(Phone::Answers).await;

    let call = app.dial(Dial::sip(&uri)).await.expect("bob answers");
    assert!(call.is_outbound());
    assert_eq!(call.state(), CallState::Active);
    assert_eq!(call.caller().transport(), Transport::Sip);
    assert_eq!(&next_accepted(&mut events).await, call.connection_id());
    assert_eq!(app.call_count(), 1);
    call.hold().await.expect("hold");
    call.resume().await.expect("resume");

    // It counts against the limit.
    assert!(matches!(
        app.dial(Dial::sip(&uri)).await,
        Err(AppError::CallRefused(RejectCause::CallLimit))
    ));

    call.end(EndReason::Normal).await.expect("hang up");
    assert!(matches!(call.ended().await, CallEndReason::EndedByApp(_)));
    assert_nothing_held(&app, 1).await;
    task.abort();
    let _ = bob.shutdown_gracefully(None).await;
}

#[tokio::test]
async fn a_call_ends_when_the_person_called_hangs_up() {
    let app = app(1).await;
    let (bob, addr) = sip_endpoint("bob").await;
    let dialing = {
        let target = Dial::sip(format!("sip:bob@{addr}"));
        app.dial(target)
    };
    let answering = async {
        let incoming = bob.get_incoming_call().await.expect("bob's phone rings");
        bob.accept_call(&incoming.session_id).await.expect("accept");
        incoming.session_id
    };
    let (call, leg) = tokio::join!(dialing, answering);
    let call = call.expect("bob answers");
    bob.bye(&leg).send().await.expect("bob hangs up");
    assert!(matches!(call.ended().await, CallEndReason::CallerLeft(_)));
    assert_nothing_held(&app, 1).await;
    let _ = bob.shutdown_gracefully(None).await;
}

#[tokio::test]
async fn an_unanswered_call_is_an_error_and_frees_its_slot() {
    let app = app(1).await;
    for does in [Phone::Declines, Phone::Rings, Phone::Declines] {
        let (bob, uri, task) = phone(does).await;
        let dial = Dial::sip(&uri).ring_timeout(Duration::from_secs(match does {
            Phone::Rings => 1,
            _ => 10,
        }));
        // Each uses the only slot, so the one before has given it back.
        let error = app.dial(dial).await.expect_err("nobody answers");
        assert!(
            matches!(error, AppError::NotAnswered { .. }),
            "unexpected error: {error}"
        );
        task.abort();
        let _ = bob.shutdown_gracefully(None).await;
    }
    assert_nothing_held(&app, 1).await;
}

#[tokio::test]
async fn giving_up_on_a_dial_hangs_up() {
    let app = app(1).await;
    let (bob, uri, task) = phone(Phone::Rings).await;
    let gave_up = tokio::time::timeout(Duration::from_millis(500), app.dial(Dial::sip(&uri))).await;
    assert!(gave_up.is_err(), "bob does not answer");
    assert_nothing_held(&app, 1).await;
    task.abort();
    let _ = bob.shutdown_gracefully(None).await;
}

#[tokio::test]
async fn a_draining_app_and_an_app_without_sip_place_no_calls() {
    let app = app(1).await;
    app.drain(Duration::from_secs(1)).await;
    assert!(matches!(
        app.dial(Dial::sip("sip:bob@127.0.0.1:9")).await,
        Err(AppError::CallRefused(RejectCause::Draining))
    ));

    let app = builder().max_calls(1).build().await.expect("build app");
    assert!(matches!(
        app.dial(Dial::sip("sip:bob@127.0.0.1:9")).await,
        Err(AppError::Core(_))
    ));
    assert_nothing_held(&app, 1).await;
}

/// A callback: call bob, then ring alice and connect the two.
#[tokio::test]
async fn a_dialed_call_can_be_connected_to_a_user() {
    let password = registrar_password();
    let app = RvoipApp::builder()
        .callers(CallerPolicy::sip_only())
        .sip(
            sip_callers()
                .allow(Role::User, [Capability::Voice])
                .registrar_users([("alice", password.as_str())]),
        )
        .users(UserPolicy::named(["alice"]))
        .build()
        .await
        .expect("build SIP app");
    let gateway = app.addresses().sip.expect("SIP listener");
    let (alice, alice_answers) = user(gateway, &password, true).await;
    let (bob, uri, bob_answers) = phone(Phone::Answers).await;

    let call = app.dial(Dial::sip(&uri)).await.expect("bob answers");
    let leg = call.connect_user("alice").await.expect("alice answers");
    assert_eq!(leg.caller_connection(), call.connection_id());
    call.end(EndReason::Normal).await.expect("hang up");
    assert!(matches!(leg.ended().await, LegEndReason::CallEnded));
    assert_nothing_held(&app, DEFAULT_MAX_CALLS).await;

    alice_answers.abort();
    bob_answers.abort();
    let _ = alice.shutdown_gracefully(None).await;
    let _ = bob.shutdown_gracefully(None).await;
}
