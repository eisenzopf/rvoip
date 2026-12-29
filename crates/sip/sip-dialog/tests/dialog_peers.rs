//! A call talks only to the addresses its policy allows, whatever the peer
//! puts in Contact and Record-Route. Real UDP sockets play the peers: the
//! dialled phone on 127.0.0.1 and other machines on 127.0.0.2 and up.

#[path = "support/phones.rs"]
mod phones;

use phones::{answer, contact, header, Caller, Phone, SDP};
use rvoip_sip_core::{types::uri::Host, HeaderName, Message, Method, Request, TypedHeader, Uri};
use rvoip_sip_dialog::{DialogPeerPolicy, DialogState};
use rvoip_sip_transport::{
    resolver::{ResolvedTarget, Resolver, ResolverError},
    transport::TransportType,
};
use std::sync::Arc;
use std::{net::SocketAddr, time::Duration};

/// A caller whose policy lists these networks.
async fn caller(networks: &[&str]) -> Caller {
    let networks = networks.iter().map(|text| text.parse().unwrap());
    let peers = DialogPeerPolicy::new(networks.collect());
    Caller::start(|config| config.with_dialog_peers(Some(peers))).await
}

/// A request that the other side of the call `invite` sends to us.
fn from_peer(method: &str, invite: &Request, cseq: u32, from: SocketAddr, more: &str) -> String {
    let ours = header(invite, HeaderName::From);
    let theirs = header(invite, HeaderName::To);
    format!(
        "{method} sip:connect@127.0.0.1 SIP/2.0\r\n\
         Via: SIP/2.0/UDP {from};branch=z9hG4bK{method}{cseq}{}\r\n\
         From: {};tag=phone\r\nTo: {}\r\n{}CSeq: {cseq} {method}\r\n\
         Max-Forwards: 70\r\n{more}Content-Length: 0\r\n\r\n",
        from.port(),
        theirs.trim_end().trim_start_matches("To: "),
        ours.trim_end().trim_start_matches("From: "),
        header(invite, HeaderName::CallId),
    )
}

#[tokio::test]
async fn an_answer_that_names_a_foreign_address_ends_the_call_at_its_source() {
    let (caller, phone, other) = (
        caller(&[]).await,
        Phone::on("127.0.0.1").await,
        Phone::on("127.0.0.2").await,
    );
    let (_, invite, from) = caller.dial(&phone).await;
    let named = [contact(other.address())];
    phone.answer(&invite, from, "200 OK", &named).await;
    phone.request(Method::Ack).await;
    let (bye, _) = phone.request(Method::Bye).await;
    // A repeated answer gets its ACK again, but no second BYE.
    phone.answer(&invite, from, "200 OK", &named).await;
    phone.request(Method::Ack).await;
    phone.answer(&bye, from, "200 OK", &[]).await;
    other.hears_nothing().await;
    caller.stop().await;
}

#[tokio::test]
async fn a_foreign_first_route_is_refused_and_a_private_contact_behind_a_good_one_is_not() {
    let (caller, phone, other) = (
        caller(&[]).await,
        Phone::on("127.0.0.1").await,
        Phone::on("127.0.0.2").await,
    );
    let (_, invite, from) = caller.dial(&phone).await;
    let route = |address| format!("Record-Route: <sip:{address};lr>");
    phone
        .answer(
            &invite,
            from,
            "200 OK",
            &[route(other.address()), contact(phone.address())],
        )
        .await;
    phone.request(Method::Ack).await;
    phone.request(Method::Bye).await;
    other.hears_nothing().await;

    let (id, invite, from) = caller.dial(&phone).await;
    phone
        .answer(
            &invite,
            from,
            "200 OK",
            &[route(phone.address()), contact(other.address())],
        )
        .await;
    phone.request(Method::Ack).await;
    caller.confirmed(&id).await;
    for method in [Method::Info, Method::Update, Method::Bye] {
        caller.ask(&id, method.clone()).await;
        let (request, from) = phone.request(method).await;
        assert_eq!(
            request.uri.to_string(),
            format!("sip:phone@{}", other.address())
        );
        phone.answer(&request, from, "200 OK", &[]).await;
    }
    other.hears_nothing().await;
    caller.stop().await;
}

#[tokio::test]
async fn a_listed_network_and_another_port_work_for_every_request() {
    let (caller, phone, other) = (
        caller(&["127.0.0.2/32"]).await,
        Phone::on("127.0.0.1").await,
        Phone::on("127.0.0.2").await,
    );
    let (id, _) = caller.answered(&phone, &other).await;
    other.request(Method::Ack).await;
    caller.confirmed(&id).await;
    // The refresh moves the call to a third address, and back to a new port.
    let third = Phone::on("127.0.0.1").await;
    let mut now = &other;
    for next in [&third, &other] {
        caller.ask(&id, Method::Invite).await;
        let (request, from) = now.request(Method::Invite).await;
        now.answer(&request, from, "200 OK", &[contact(next.address())])
            .await;
        next.request(Method::Ack).await;
        caller.ask(&id, Method::Info).await;
        let (request, from) = next.request(Method::Info).await;
        next.answer(&request, from, "200 OK", &[]).await;
        now = next;
    }
    caller.ask(&id, Method::Bye).await;
    now.request(Method::Bye).await;
    caller.stop().await;
}

#[tokio::test]
async fn a_refresh_answered_with_a_foreign_address_keeps_the_old_one() {
    let (caller, phone, other) = (
        caller(&[]).await,
        Phone::on("127.0.0.1").await,
        Phone::on("127.0.0.2").await,
    );
    let (id, _) = caller.answered(&phone, &phone).await;
    phone.request(Method::Ack).await;
    caller.confirmed(&id).await;
    for method in [Method::Invite, Method::Update] {
        caller.ask(&id, method.clone()).await;
        let (request, from) = phone.request(method.clone()).await;
        phone
            .answer(&request, from, "200 OK", &[contact(other.address())])
            .await;
        if method == Method::Invite {
            phone.request(Method::Ack).await;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(caller.state(&id), Some(DialogState::Confirmed));
    }
    caller.ask(&id, Method::Bye).await;
    phone.request(Method::Bye).await;
    other.hears_nothing().await;
    caller.stop().await;
}

#[tokio::test]
async fn a_forged_answer_is_dropped_and_the_real_one_counts() {
    let (caller, phone, forger) = (
        caller(&[]).await,
        Phone::on("127.0.0.1").await,
        Phone::on("127.0.0.2").await,
    );
    let (id, invite, from) = caller.dial(&phone).await;
    forger
        .answer(&invite, from, "200 OK", &[contact(forger.address())])
        .await;
    forger.hears_nothing().await;
    assert_ne!(caller.state(&id), Some(DialogState::Confirmed));
    phone
        .answer(&invite, from, "200 OK", &[contact(phone.address())])
        .await;
    phone.request(Method::Ack).await;
    caller.confirmed(&id).await;
    caller.stop().await;
}

#[tokio::test]
async fn a_request_from_a_foreign_address_gets_403_and_changes_nothing() {
    let (caller, phone, forger) = (
        caller(&[]).await,
        Phone::on("127.0.0.1").await,
        Phone::on("127.0.0.2").await,
    );
    let (id, invite) = caller.answered(&phone, &phone).await;
    phone.request(Method::Ack).await;
    caller.confirmed(&id).await;
    for (cseq, method) in ["INVITE", "UPDATE", "INFO", "PRACK", "BYE"]
        .iter()
        .enumerate()
    {
        let more = format!("{}\r\n", contact(forger.address()));
        let text = from_peer(method, &invite, cseq as u32 + 10, forger.address(), &more);
        forger
            .0
            .send_to(text.as_bytes(), caller.address)
            .await
            .unwrap();
        let (message, _) = forger
            .next_within(Duration::from_secs(5))
            .await
            .expect(method);
        let Message::Response(response) = message else {
            panic!("{method} was not answered")
        };
        assert_eq!(response.status_code(), 403, "{method}");
        assert_eq!(caller.state(&id), Some(DialogState::Confirmed), "{method}");
    }
    let text = from_peer("ACK", &invite, 10, forger.address(), "");
    forger
        .0
        .send_to(text.as_bytes(), caller.address)
        .await
        .unwrap();
    forger.hears_nothing().await;
    // The real phone still ends its call.
    let text = from_peer("BYE", &invite, 1, phone.address(), "");
    phone
        .0
        .send_to(text.as_bytes(), caller.address)
        .await
        .unwrap();
    let (message, _) = phone.next_within(Duration::from_secs(5)).await.unwrap();
    assert!(matches!(message, Message::Response(response) if response.status_code() == 200));
    caller.stop().await;
}

#[tokio::test]
async fn a_reliable_provisional_answer_leads_its_prack_or_ends_the_dial() {
    let (caller, phone, other) = (
        caller(&[]).await,
        Phone::on("127.0.0.1").await,
        Phone::on("127.0.0.2").await,
    );
    let second = Phone::on("127.0.0.1").await;
    let reliable = |address| [contact(address), "Require: 100rel".into(), "RSeq: 7".into()];
    let (_, invite, from) = caller.dial(&phone).await;
    phone
        .answer(&invite, from, "183 Progress", &reliable(second.address()))
        .await;
    let (prack, _) = second.request(Method::Prack).await;
    assert_eq!(
        prack.uri.to_string(),
        format!("sip:phone@{}", second.address())
    );

    let (_, invite, from) = caller.dial(&phone).await;
    phone
        .answer(&invite, from, "183 Progress", &reliable(other.address()))
        .await;
    let (cancel, _) = phone.request(Method::Cancel).await;
    assert_eq!(cancel.uri, invite.uri);
    other.hears_nothing().await;
    caller.stop().await;
}

#[tokio::test]
async fn an_unreliable_provisional_or_a_redirect_moves_nothing() {
    let (caller, phone, other) = (
        caller(&[]).await,
        Phone::on("127.0.0.1").await,
        Phone::on("127.0.0.2").await,
    );
    let (_, invite, from) = caller.dial(&phone).await;
    phone
        .answer(&invite, from, "180 Ringing", &[contact(other.address())])
        .await;
    phone
        .answer(&invite, from, "302 Moved", &[contact(other.address())])
        .await;
    phone.request(Method::Ack).await;
    other.hears_nothing().await;
    caller.stop().await;
}

#[tokio::test]
async fn a_contact_that_changes_the_request_or_names_ourselves_is_refused() {
    let (caller, phone) = (caller(&[]).await, Phone::on("127.0.0.1").await);
    let address = phone.address();
    for bad in [
        format!("Contact: <sip:phone@{address}?Subject=x>"),
        format!("Contact: <sip:phone@{address};method=INVITE>"),
        contact(caller.address),
        "Contact: <sip:phone@224.0.0.1:5060>".into(),
        "Contact: <sip:phone@169.254.169.254:80>".into(),
        "Contact: <sip:phone@[::ffff:127.0.0.2]:5060>".into(),
    ] {
        let (_, invite, from) = caller.dial(&phone).await;
        phone.answer(&invite, from, "200 OK", &[bad.clone()]).await;
        phone.request(Method::Ack).await;
        let (bye, _) = phone.request(Method::Bye).await;
        phone.answer(&bye, from, "200 OK", &[]).await;
        assert!(bye.header(&HeaderName::Route).is_none(), "{bad}");
    }
    caller.stop().await;
}

#[tokio::test]
async fn a_second_branch_that_answers_is_closed_where_we_dialled() {
    let (caller, phone, other) = (
        caller(&[]).await,
        Phone::on("127.0.0.1").await,
        Phone::on("127.0.0.2").await,
    );
    let (id, invite, from) = caller.dial(&phone).await;
    phone
        .answer(&invite, from, "200 OK", &[contact(phone.address())])
        .await;
    phone.request(Method::Ack).await;
    caller.confirmed(&id).await;
    let late = answer(&invite, "200 OK", "second", &[contact(other.address())]);
    phone.0.send_to(late.as_bytes(), from).await.unwrap();
    phone.request(Method::Ack).await;
    let (bye, _) = phone.request(Method::Bye).await;
    assert_eq!(bye.to().unwrap().tag(), Some("second"));
    phone.0.send_to(late.as_bytes(), from).await.unwrap();
    phone.request(Method::Ack).await;
    other.hears_nothing().await;
    assert_eq!(caller.state(&id), Some(DialogState::Confirmed));
    caller.stop().await;
}

#[tokio::test]
async fn a_new_call_that_names_a_foreign_address_is_refused_before_it_rings() {
    let (caller, phone, other) = (
        caller(&["127.0.0.1/32"]).await,
        Phone::on("127.0.0.1").await,
        Phone::on("127.0.0.2").await,
    );
    let invite = |from: SocketAddr, named: SocketAddr, id: u32| {
        format!(
            "INVITE sip:connect@127.0.0.1 SIP/2.0\r\n\
             Via: SIP/2.0/UDP {from};branch=z9hG4bKnew{id}\r\n\
             From: <sip:a@{from}>;tag=a{id}\r\nTo: <sip:connect@127.0.0.1>\r\n\
             Call-ID: new-{id}\r\nCSeq: 1 INVITE\r\nMax-Forwards: 70\r\n\
             {}\r\nContent-Length: 0\r\n\r\n",
            contact(named)
        )
    };
    // From a listed address with a foreign Contact, then from a foreign one.
    for (id, source, named) in [(1, &phone, &other), (2, &other, &phone)] {
        let text = invite(source.address(), named.address(), id);
        source
            .0
            .send_to(text.as_bytes(), caller.address)
            .await
            .unwrap();
        loop {
            let (message, _) = source.next_within(Duration::from_secs(5)).await.unwrap();
            if let Message::Response(response) = message {
                if response.status_code() >= 200 {
                    assert_eq!(response.status_code(), 403);
                    assert!(!response
                        .headers
                        .iter()
                        .any(|header| matches!(header, TypedHeader::Contact(_))));
                    break;
                }
            }
        }
    }
    caller.stop().await;
}

/// A new call behind a route is refused like an answer if its Contact would
/// change our later requests.
#[tokio::test]
async fn a_new_call_behind_a_route_whose_contact_changes_the_request_is_refused() {
    let (caller, phone) = (caller(&["127.0.0.1"]).await, Phone::on("127.0.0.1").await);
    let address = phone.address();
    for (id, changed) in ["?Subject=x", ";method=BYE"].iter().enumerate() {
        let text = format!(
            "INVITE sip:connect@127.0.0.1 SIP/2.0\r\n\
             Via: SIP/2.0/UDP {address};branch=z9hG4bKrouted{id}\r\n\
             From: <sip:phone@127.0.0.1>;tag=phone{id}\r\nTo: <sip:connect@127.0.0.1>\r\n\
             Call-ID: routed-{id}-{address}\r\nCSeq: 1 INVITE\r\nMax-Forwards: 70\r\n\
             Record-Route: <sip:{address};lr>\r\n\
             Contact: <sip:phone@{address}{changed}>\r\nContent-Length: 0\r\n\r\n"
        );
        phone
            .0
            .send_to(text.as_bytes(), caller.address)
            .await
            .unwrap();
        loop {
            let (message, _) = phone.next_within(Duration::from_secs(5)).await.unwrap();
            if let Message::Response(response) = message {
                if response.status_code() >= 200 {
                    assert_eq!(response.status_code(), 403, "{changed}");
                    break;
                }
            }
        }
    }
    caller.stop().await;
}

/// A name in a Contact is looked up once, when it is checked. A later lookup
/// that leads elsewhere doesn't move the requests of the call.
#[tokio::test]
async fn a_name_that_later_leads_elsewhere_does_not_move_the_call() {
    struct Moving(std::sync::Mutex<SocketAddr>);
    #[async_trait::async_trait]
    impl Resolver for Moving {
        async fn resolve(&self, uri: &Uri) -> Result<Vec<ResolvedTarget>, ResolverError> {
            let address = match &uri.host {
                Host::Address(ip) => SocketAddr::new(*ip, uri.port.unwrap_or(5060)),
                _ => *self.0.lock().unwrap(),
            };
            Ok(vec![ResolvedTarget::immediate(address, TransportType::Udp)])
        }
    }
    let (caller, phone, other) = (
        caller(&["127.0.0.2"]).await,
        Phone::on("127.0.0.1").await,
        Phone::on("127.0.0.2").await,
    );
    let lookup = Arc::new(Moving(std::sync::Mutex::new(phone.address())));
    let manager = caller.api.dialog_manager().inner_manager();
    manager.set_resolver(Some(lookup.clone()));

    let (id, invite, from) = caller.dial(&phone).await;
    let named = format!(
        "Contact: <sip:phone@carrier.test:{}>",
        phone.address().port()
    );
    phone.answer(&invite, from, "200 OK", &[named]).await;
    phone.request(Method::Ack).await;
    caller.confirmed(&id).await;

    // The name now leads to a machine that the policy would even allow.
    *lookup.0.lock().unwrap() = other.address();
    for method in [Method::Info, Method::Bye] {
        caller.ask(&id, method.clone()).await;
        let (request, from) = phone.request(method).await;
        phone.answer(&request, from, "200 OK", &[]).await;
    }
    other.hears_nothing().await;
    caller.stop().await;
}

/// Without a list any machine of the Internet may call, but the source of a
/// UDP packet can be forged: an internal one has to be listed.
#[tokio::test]
async fn a_new_call_from_an_internal_address_needs_a_listing() {
    let (caller, phone) = (caller(&[]).await, Phone::on("127.0.0.1").await);
    let address = phone.address();
    let text = format!(
        "INVITE sip:connect@127.0.0.1 SIP/2.0\r\n\
         Via: SIP/2.0/UDP {address};branch=z9hG4bKinside\r\n\
         From: <sip:phone@127.0.0.1>;tag=phone\r\nTo: <sip:connect@127.0.0.1>\r\n\
         Call-ID: inside-{address}\r\nCSeq: 1 INVITE\r\nMax-Forwards: 70\r\n\
         {}\r\nContent-Length: 0\r\n\r\n",
        contact(address)
    );
    phone
        .0
        .send_to(text.as_bytes(), caller.address)
        .await
        .unwrap();
    let (message, _) = phone.next_within(Duration::from_secs(5)).await.unwrap();
    let Message::Response(response) = message else {
        panic!("the call was not answered")
    };
    assert_eq!(response.status_code(), 403);
    caller.stop().await;
}

/// A message with an SDP that asks for audio at `address`. With `hidden`, a
/// byte in its name is no text: a check that gives up on such a body would let
/// the address through to whoever reads the body less strictly.
fn with_audio_at(message: &str, address: &str, hidden: bool) -> Vec<u8> {
    let sdp = SDP.replace("127.0.0.1", address);
    let message = message.replace(
        "Content-Length: 0\r\n\r\n",
        &format!(
            "Content-Type: application/sdp\r\nContent-Length: {}\r\n\r\n{sdp}",
            sdp.len()
        ),
    );
    let mut message = message.into_bytes();
    if hidden {
        let name = message.windows(3).rposition(|part| part == b"s=-").unwrap();
        message[name + 2] = 0xff;
    }
    message
}

/// Each test runs with a plain SDP and with one that has a wrong byte.
const PLAIN_AND_HIDDEN: [bool; 2] = [false, true];

#[tokio::test]
async fn an_answer_that_asks_for_audio_at_a_foreign_machine_ends_the_call() {
    for (status, hidden) in [
        ("200 OK", false),
        ("183 Progress", false),
        ("200 OK", true),
        ("183 Progress", true),
    ] {
        let (caller, phone) = (caller(&[]).await, Phone::on("127.0.0.1").await);
        let (id, invite, from) = caller.dial(&phone).await;
        let mut named = vec![contact(phone.address())];
        if status.starts_with("183") {
            named.extend(["Require: 100rel".into(), "RSeq: 7".into()]);
        }
        let answer = answer(&invite, status, "phone", &named);
        let text = with_audio_at(&answer, "127.0.0.2", hidden);
        phone.0.send_to(&text, from).await.unwrap();
        if status.starts_with("183") {
            phone.request(Method::Cancel).await;
        } else {
            phone.request(Method::Ack).await;
            phone.request(Method::Bye).await;
        }
        assert_ne!(caller.state(&id), Some(DialogState::Confirmed));
        caller.stop().await;
    }
}

#[tokio::test]
async fn an_offer_that_asks_for_audio_at_a_foreign_machine_gets_488() {
    let (caller, phone) = (caller(&[]).await, Phone::on("127.0.0.1").await);
    let (id, invite) = caller.answered(&phone, &phone).await;
    phone.request(Method::Ack).await;
    caller.confirmed(&id).await;
    let more = format!("{}\r\n", contact(phone.address()));
    for (cseq, method, hidden) in [
        (1, "INVITE", false),
        (2, "UPDATE", false),
        (3, "INVITE", true),
        (4, "UPDATE", true),
    ] {
        let text = from_peer(method, &invite, cseq, phone.address(), &more);
        let text = with_audio_at(&text, "127.0.0.2", hidden);
        phone.0.send_to(&text, caller.address).await.unwrap();
        let (message, _) = phone.next_within(Duration::from_secs(5)).await.unwrap();
        let Message::Response(response) = message else {
            panic!("{method} was not answered")
        };
        assert_eq!(response.status_code(), 488, "{method} {hidden}");
        assert_eq!(caller.state(&id), Some(DialogState::Confirmed), "{method}");
        if method == "INVITE" {
            let ack = from_peer("ACK", &invite, cseq, phone.address(), "");
            phone
                .0
                .send_to(ack.as_bytes(), caller.address)
                .await
                .unwrap();
        }
    }
    caller.stop().await;
}

/// A body that nobody can read names no address that could be checked.
#[tokio::test]
async fn an_offer_that_cannot_be_read_gets_488() {
    let (caller, phone) = (caller(&[]).await, Phone::on("127.0.0.1").await);
    let (id, invite) = caller.answered(&phone, &phone).await;
    phone.request(Method::Ack).await;
    caller.confirmed(&id).await;
    let more = format!(
        "{}\r\nContent-Type: application/sdp\r\n",
        contact(phone.address())
    );
    let text = from_peer("UPDATE", &invite, 1, phone.address(), &more).replace(
        "Content-Length: 0\r\n\r\n",
        "Content-Length: 23\r\n\r\nc=IN IP4 198.51.100.9\r\n",
    );
    phone
        .0
        .send_to(text.as_bytes(), caller.address)
        .await
        .unwrap();
    let (message, _) = phone.next_within(Duration::from_secs(5)).await.unwrap();
    let Message::Response(response) = message else {
        panic!("UPDATE was not answered")
    };
    assert_eq!(response.status_code(), 488);
    assert_eq!(caller.state(&id), Some(DialogState::Confirmed));
    caller.stop().await;
}

#[tokio::test]
async fn a_new_call_that_asks_for_audio_at_a_foreign_machine_gets_488() {
    for hidden in PLAIN_AND_HIDDEN {
        let (caller, phone) = (caller(&["127.0.0.1"]).await, Phone::on("127.0.0.1").await);
        let address = phone.address();
        let text = format!(
            "INVITE sip:connect@127.0.0.1 SIP/2.0\r\n\
         Via: SIP/2.0/UDP {address};branch=z9hG4bKaudio\r\n\
         From: <sip:phone@127.0.0.1>;tag=phone\r\nTo: <sip:connect@127.0.0.1>\r\n\
         Call-ID: audio-{address}\r\nCSeq: 1 INVITE\r\nMax-Forwards: 70\r\n\
         {}\r\nContent-Length: 0\r\n\r\n",
            contact(address)
        );
        let text = with_audio_at(&text, "127.0.0.2", hidden);
        phone.0.send_to(&text, caller.address).await.unwrap();
        loop {
            let (message, _) = phone.next_within(Duration::from_secs(5)).await.unwrap();
            if let Message::Response(response) = message {
                if response.status_code() >= 200 {
                    assert_eq!(response.status_code(), 488, "{hidden}");
                    break;
                }
            }
        }
        caller.stop().await;
    }
}
