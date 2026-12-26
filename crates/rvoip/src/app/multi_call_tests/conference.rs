//! More than two people on a call.

use super::*;

/// Someone with a phone, on one call.
struct Person {
    phone: Arc<UnifiedCoordinator>,
    leg: rvoip_sip::SessionId,
}

impl Person {
    /// Whether they hear anything while `speaker` talks, and nobody else does.
    async fn hears(&self, speaker: &Person) -> bool {
        let mut heard = self
            .phone
            .subscribe_to_audio(&self.leg)
            .await
            .expect("listen");
        let mut tick = tokio::time::interval(Duration::from_millis(20));
        let mut timestamp = 0_u32;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline {
            tokio::select! {
                _ = tick.tick() => {
                    // A loud 400 Hz square wave.
                    let samples = (0..160)
                        .map(|n| if n / 10 % 2 == 0 { 12_000 } else { -12_000 })
                        .collect();
                    let frame = rvoip_sip::AudioFrame::new(samples, 8_000, 1, timestamp);
                    let _ = speaker.phone.send_audio(&speaker.leg, frame).await;
                    timestamp = timestamp.wrapping_add(160);
                }
                frame = heard.recv() => {
                    let frame = frame.expect("the call is up");
                    if frame.samples.iter().any(|sample| sample.unsigned_abs() > 4_000) {
                        return true;
                    }
                }
            }
        }
        false
    }
}

/// Register `name`'s phone.
async fn register(gateway: SocketAddr, name: &str, password: &str) -> Arc<UnifiedCoordinator> {
    let (phone, _) = sip_endpoint(name).await;
    let registration = phone
        .register(format!("sip:{gateway}"), name, password)
        .with_from_uri(format!("sip:{name}@test.local"))
        .with_expires(300)
        .send()
        .await
        .expect("send REGISTER");
    eventually_async(|| async { phone.is_registered(&registration).await.unwrap_or(false) }).await;
    phone
}

async fn pick_up(phone: &Arc<UnifiedCoordinator>) -> Person {
    let incoming = phone.get_incoming_call().await.expect("the phone rings");
    phone
        .accept_call(&incoming.session_id)
        .await
        .expect("answer");
    Person {
        phone: Arc::clone(phone),
        leg: incoming.session_id,
    }
}

struct Fixture {
    app: RvoipApp,
    call: Call,
    caller: Person,
    phones: Vec<Arc<UnifiedCoordinator>>,
}

impl Fixture {
    async fn new() -> Self {
        let password = registrar_password();
        let app = RvoipApp::builder()
            .callers(CallerPolicy::sip_only())
            .sip(
                sip_callers()
                    .allow(Role::User, [Capability::Voice])
                    .registrar_users([("alice", password.as_str()), ("bob", password.as_str())]),
            )
            .users(UserPolicy::named(["alice", "bob"]))
            .build()
            .await
            .expect("build SIP app");
        let mut events = app.subscribe_events();
        let gateway = app.addresses().sip.expect("SIP listener");
        let phones = vec![
            register(gateway, "alice", &password).await,
            register(gateway, "bob", &password).await,
        ];
        let (phone, addr) = sip_endpoint("caller").await;
        let leg = invite(&phone, addr, gateway).await;
        let connection = next_accepted(&mut events).await;
        answered(&phone, &leg).await;
        let call = the_call(&app, &connection);
        Self {
            app,
            call,
            caller: Person { phone, leg },
            phones,
        }
    }

    async fn add(&self, name: &str) -> (ConnectedLeg, Person) {
        let phone = &self.phones[usize::from(name == "bob")];
        let (leg, person) = tokio::join!(self.call.add_user(name), pick_up(phone));
        (leg.expect("the user joins"), person)
    }

    async fn finish(self) {
        self.call.end(EndReason::Normal).await.expect("hang up");
        assert_nothing_held(&self.app, DEFAULT_MAX_CALLS).await;
        for phone in self.phones.iter().chain([&self.caller.phone]) {
            let _ = phone.shutdown_gracefully(None).await;
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn everyone_hears_everyone_but_themselves() {
    let fixture = Fixture::new().await;
    let (alice_leg, alice) = fixture.add("alice").await;
    assert!(alice.hears(&fixture.caller).await, "one user is bridged");

    let (bob_leg, bob) = fixture.add("bob").await;
    let caller = &fixture.caller;
    for (listener, speaker) in [
        (&alice, caller),
        (&bob, caller),
        (caller, &alice),
        (&bob, &alice),
        (caller, &bob),
        (&alice, &bob),
    ] {
        assert!(listener.hears(speaker).await);
    }
    // Bob's last words are still on their way to the caller.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!caller.hears(caller).await, "nobody hears themselves");

    // Alice hangs up her phone; the other two go on.
    alice.phone.bye(&alice.leg).send().await.expect("alice BYE");
    assert!(matches!(
        alice_leg.ended().await,
        LegEndReason::EmployeeLeft(_)
    ));
    assert!(!bob_leg.is_ended());
    assert!(bob.hears(caller).await);
    assert!(caller.hears(&bob).await);

    // She can come back.
    let (_, alice) = fixture.add("alice").await;
    assert!(alice.hears(&bob).await);

    bob_leg.hang_up().await.expect("take bob off");
    assert!(alice.hears(caller).await);
    fixture.finish().await;
}

/// When the mixer is down to the caller, the next user is bridged as usual.
#[tokio::test(flavor = "multi_thread")]
async fn a_call_goes_back_to_one_user() {
    let fixture = Fixture::new().await;
    let (alice_leg, _) = fixture.add("alice").await;
    let (bob_leg, _) = fixture.add("bob").await;
    assert!(matches!(
        fixture.call.connect_user("carol").await,
        Err(AppError::Policy(_))
    ));
    // Asking again returns the same leg.
    let again = fixture.call.connect_user("bob").await.expect("bob is here");
    assert_eq!(again.user_connection(), bob_leg.user_connection());

    alice_leg.hang_up().await.expect("take alice off");
    bob_leg.hang_up().await.expect("take bob off");
    let (leg, alice) = tokio::join!(
        fixture.call.connect_user("alice"),
        pick_up(&fixture.phones[0])
    );
    leg.expect("alice is back");
    assert!(alice.hears(&fixture.caller).await);
    assert!(fixture.caller.hears(&alice).await);
    fixture.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_user_who_does_not_answer_changes_nothing() {
    let fixture = Fixture::new().await;
    let (_, alice) = fixture.add("alice").await;
    let ringing = tokio::time::timeout(Duration::from_secs(1), fixture.call.add_user("bob")).await;
    assert!(ringing.is_err(), "bob does not answer");
    assert!(alice.hears(&fixture.caller).await);
    assert!(fixture.caller.hears(&alice).await);
    fixture.finish().await;
}
