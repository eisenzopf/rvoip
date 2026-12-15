//! The fake adapter and stream behave as documented, and an accepted call
//! runs through a real orchestrator.

use rvoip_core::adapter::{ConnectionAdapter, EndReason};
use rvoip_core::capability::CapabilityDescriptor;
use rvoip_core::connection::Direction;
use rvoip_core::error::RvoipError;
use rvoip_core::ids::{ConnectionId, ConversationId, MessageId, ParticipantId};
use rvoip_core::message::{ContentType, Message, MessageOrigin, MessageRecipients};
use rvoip_core::stream::MediaStream;
use rvoip_testkit::{
    accepted_inbound_call, AdapterCall, FakeConnectionAdapter, FakeMediaStream,
    DEFAULT_CHANNEL_CAPACITY,
};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc::error::TrySendError;

#[tokio::test]
async fn stream_inbound_receiver_has_one_owner_and_reservations_roll_back() {
    let stream = FakeMediaStream::pcmu();
    let reservation = stream.reserve_frames_in().expect("first reservation");
    assert!(matches!(
        stream.try_frames_in(),
        Err(RvoipError::InvalidState(_))
    ));
    drop(reservation);
    let mut inbound = stream
        .try_frames_in()
        .expect("a dropped reservation returns the receiver");
    assert!(matches!(
        stream.try_frames_in(),
        Err(RvoipError::InvalidState(_))
    ));

    stream
        .push_inbound(stream.frame(&b"abc"[..], 160))
        .await
        .expect("push inbound");
    let frame = inbound.recv().await.expect("inbound frame");
    assert_eq!(&frame.payload[..], b"abc");
    assert_eq!(frame.stream_id, stream.id());
    assert_eq!(frame.timestamp_rtp, 160);
}

#[tokio::test]
async fn stream_records_outbound_frames_and_close() {
    let stream = Arc::new(FakeMediaStream::pcmu());
    let mut outbound = stream.take_outbound().expect("outbound receiver");
    assert!(stream.take_outbound().is_none());
    stream
        .try_frames_out()
        .expect("outbound sender")
        .send(stream.frame(&b"out"[..], 0))
        .await
        .expect("write frame");
    assert_eq!(&outbound.recv().await.expect("frame").payload[..], b"out");

    assert!(!stream.is_closed());
    stream.clone().close().await.expect("close");
    assert!(stream.is_closed());
}

#[tokio::test]
async fn adapter_records_commands_and_reports_its_streams() {
    let stream = Arc::new(FakeMediaStream::pcmu());
    let (adapter, _events) = FakeConnectionAdapter::builder()
        .stream(stream.clone())
        .build();
    let connection = ConnectionId::new();
    adapter.accept(connection.clone()).await.expect("accept");
    adapter
        .send_dtmf(connection.clone(), "12#", 100)
        .await
        .expect("dtmf");
    adapter
        .end(connection.clone(), EndReason::Normal)
        .await
        .expect("end");
    let calls = adapter.calls();
    assert!(matches!(&calls[0], AdapterCall::Accept(id) if *id == connection));
    assert!(
        matches!(&calls[1], AdapterCall::SendDtmf(id, digits, 100) if *id == connection && digits == "12#")
    );
    assert!(matches!(&calls[2], AdapterCall::End(id, EndReason::Normal) if *id == connection));

    let streams = adapter.streams(connection).await.expect("streams");
    assert_eq!(streams.len(), 1);
    assert_eq!(streams[0].id(), stream.id());

    let mut first = adapter.subscribe_events();
    let mut second = adapter.subscribe_events();
    assert!(
        second.recv().await.is_none(),
        "a second subscriber gets a closed stream"
    );
    drop(_events);
    assert!(
        first.recv().await.is_none(),
        "dropping the sender ends events"
    );
}

#[tokio::test]
async fn accepted_call_reaches_the_adapter_and_ends_through_it() {
    let call = accepted_inbound_call(None).await;
    assert!(call
        .adapter
        .calls()
        .iter()
        .any(|item| matches!(item, AdapterCall::Accept(id) if *id == call.connection_id)));

    call.orch
        .end_connection(call.connection_id.clone(), EndReason::Normal)
        .await
        .expect("end connection");
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if call
                .adapter
                .calls()
                .iter()
                .any(|item| matches!(item, AdapterCall::End(id, _) if *id == call.connection_id))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the orchestrator ends the Connection through the adapter");
}

#[tokio::test]
async fn stream_channels_are_bounded_and_the_bound_is_configurable() {
    let stream = FakeMediaStream::pcmu();
    let out = stream.try_frames_out().expect("outbound sender");
    for _ in 0..DEFAULT_CHANNEL_CAPACITY {
        out.try_send(stream.frame(&b"x"[..], 0))
            .expect("room up to the default capacity");
    }
    assert!(matches!(
        out.try_send(stream.frame(&b"x"[..], 0)),
        Err(TrySendError::Full(_))
    ));

    let stream = FakeMediaStream::pcmu().with_channel_capacity(2);
    let out = stream.try_frames_out().expect("outbound sender");
    let mut outbound = stream.take_outbound().expect("outbound receiver");
    out.try_send(stream.frame(&b"a"[..], 0)).expect("first");
    out.try_send(stream.frame(&b"b"[..], 0)).expect("second");
    assert!(matches!(
        out.try_send(stream.frame(&b"c"[..], 0)),
        Err(TrySendError::Full(_))
    ));
    assert_eq!(&outbound.recv().await.expect("frame").payload[..], b"a");
    out.try_send(stream.frame(&b"c"[..], 0))
        .expect("draining one frame makes room for one more");
}

#[tokio::test]
async fn adapter_calls_keep_the_command_arguments() {
    let (adapter, _events) = FakeConnectionAdapter::builder().build();
    let connection = ConnectionId::new();
    let capabilities = CapabilityDescriptor::default();
    adapter
        .renegotiate_media(connection.clone(), capabilities)
        .await
        .expect("renegotiate");
    let message = Message {
        id: MessageId::new(),
        conversation_id: ConversationId::new(),
        origin: MessageOrigin::System,
        from_participant: ParticipantId::new(),
        to: MessageRecipients::All,
        direction: Direction::Outbound,
        content_type: ContentType::Text,
        body: "hello".into(),
        attachments: Vec::new(),
        in_reply_to: None,
        timestamp: chrono::Utc::now(),
    };
    adapter
        .send_message(connection.clone(), message)
        .await
        .expect("send message");
    let calls = adapter.calls();
    assert!(matches!(&calls[0], AdapterCall::RenegotiateMedia(id, _) if *id == connection));
    assert!(
        matches!(&calls[1], AdapterCall::SendMessage(id, message) if *id == connection && &message.body[..] == b"hello")
    );
}
