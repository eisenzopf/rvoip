//! Issue #367 end to end: an `Endpoint` call whose application sends audio
//! faster than real time.
//!
//! `EndpointAudioSender::send` waits for room in the call's bounded outbound
//! queue instead of failing, and a queue that does overflow refuses only the
//! frames that found no room: the stream stays open and later audio reaches
//! the peer. Before the fix, a 25-frame burst accepted 9 frames and every
//! later `send` failed for the rest of the call.
//!
//! Both tests run on a current-thread runtime, so the media pump can only run
//! when the producer yields. A burst of `send`s that never yields is then
//! exactly the "produced faster than real time" case, and the outcome is
//! deterministic: with the default wait `send` yields to the pump, with a
//! zero wait the tenth frame finds the queue full.

use std::time::Duration;

use rvoip_sip::{Config, Endpoint, EndpointAudioFrame, EndpointProfile, SessionError};
use tokio::sync::oneshot;
use tokio::time::timeout;

const SAMPLE_RATE: f32 = 8_000.0;
const FRAME_SAMPLES: usize = 160;
const BURST_FRAMES: usize = 25;
const PACED_FRAMES: usize = 25;
/// Pending frames the outbound queue holds (the pump's in-flight frame is
/// extra).
const QUEUE_FRAMES: usize = 9;

struct Ports {
    alice_sip: u16,
    bob_sip: u16,
    alice_media: (u16, u16),
    bob_media: (u16, u16),
}

fn tone_frame(index: usize) -> EndpointAudioFrame {
    let samples = (0..FRAME_SAMPLES)
        .map(|j| {
            let t = (index * FRAME_SAMPLES + j) as f32 / SAMPLE_RATE;
            (0.3 * (2.0 * std::f32::consts::PI * 440.0 * t).sin() * 32_767.0) as i16
        })
        .collect();
    EndpointAudioFrame::pcmu_sized_mono_8khz(samples, (index * FRAME_SAMPLES) as u32)
}

async fn endpoint(
    name: &str,
    sip_port: u16,
    media: (u16, u16),
    audio_send_timeout: Option<Duration>,
) -> Endpoint {
    let mut config = Config::local(name, sip_port).with_media_ports(media.0, media.1);
    if let Some(wait) = audio_send_timeout {
        config = config.with_audio_send_timeout(wait);
    }
    Endpoint::builder()
        .name(name)
        .profile(EndpointProfile::Custom(config))
        .build()
        .await
        .unwrap_or_else(|error| panic!("{name} endpoint starts: {error}"))
}

/// Answer one call, open its audio, and count the frames that arrive until
/// the stream goes quiet or the call ends.
async fn bob_counts_frames(mut bob: Endpoint, ready: oneshot::Sender<()>) -> usize {
    let incoming = timeout(Duration::from_secs(10), bob.wait_for_incoming())
        .await
        .expect("bob timed out waiting for the INVITE")
        .expect("bob receives the INVITE");
    let call = incoming.answer().await.expect("bob answers");
    let (_bob_tx, mut bob_rx) = call.audio().await.expect("bob opens audio").split();
    let _ = ready.send(());
    let mut frames = 0;
    while let Ok(Some(_frame)) = timeout(Duration::from_secs(2), bob_rx.recv()).await {
        frames += 1;
    }
    let _ = call.wait_for_end(Some(Duration::from_secs(5))).await;
    let _ = bob.shutdown().await;
    frames
}

/// Place a call, burst `BURST_FRAMES` frames with no pacing, pause, then
/// send `PACED_FRAMES` at 20 ms. Returns the burst's and the paced phase's
/// send results and the frames Bob received.
async fn run_call(
    ports: Ports,
    audio_send_timeout: Option<Duration>,
) -> (
    Vec<rvoip_sip::Result<()>>,
    Vec<rvoip_sip::Result<()>>,
    usize,
) {
    let _ = tracing_subscriber::fmt::try_init();
    let bob = endpoint("bob", ports.bob_sip, ports.bob_media, None).await;
    let alice = endpoint(
        "alice",
        ports.alice_sip,
        ports.alice_media,
        audio_send_timeout,
    )
    .await;
    let (ready_tx, ready_rx) = oneshot::channel();
    let bob_task = tokio::spawn(bob_counts_frames(bob, ready_tx));

    let call = alice
        .call_and_wait(
            &format!("sip:bob@127.0.0.1:{}", ports.bob_sip),
            Some(Duration::from_secs(10)),
        )
        .await
        .expect("alice's call is answered");
    let (alice_tx, _alice_rx) = call.audio().await.expect("alice opens audio").split();
    timeout(Duration::from_secs(10), ready_rx)
        .await
        .expect("bob opened audio in time")
        .expect("bob is ready");
    tokio::time::sleep(Duration::from_millis(200)).await;

    // 500 ms of audio produced as fast as possible, as TTS or a file reader
    // does. Nothing here yields unless `send` itself waits.
    let mut burst = Vec::with_capacity(BURST_FRAMES);
    for index in 0..BURST_FRAMES {
        burst.push(alice_tx.send(tone_frame(index)).await);
    }
    assert!(
        alice_tx.is_open(),
        "a burst must not close the outbound audio stream"
    );

    // Let the pump drain whatever was queued, then carry on in real time.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut paced = Vec::with_capacity(PACED_FRAMES);
    for index in BURST_FRAMES..BURST_FRAMES + PACED_FRAMES {
        paced.push(alice_tx.send(tone_frame(index)).await);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;

    call.hangup_and_wait(Some(Duration::from_secs(5)))
        .await
        .expect("alice hangs up");
    let _ = alice.shutdown().await;
    let received = timeout(Duration::from_secs(20), bob_task)
        .await
        .expect("bob finished")
        .expect("bob's task did not panic");
    (burst, paced, received)
}

fn describe(results: &[rvoip_sip::Result<()>]) -> Vec<String> {
    results
        .iter()
        .map(|result| match result {
            Ok(()) => "ok".to_string(),
            Err(error) => format!("{error:?}"),
        })
        .collect()
}

#[tokio::test(flavor = "current_thread")]
async fn a_burst_faster_than_real_time_is_paced_not_refused() {
    let (burst, paced, received) = run_call(
        Ports {
            alice_sip: 38_100,
            bob_sip: 38_101,
            alice_media: (38_110, 38_129),
            bob_media: (38_130, 38_149),
        },
        None, // Config::DEFAULT_AUDIO_SEND_TIMEOUT
    )
    .await;
    eprintln!("default wait: bob received {received} frames");

    assert!(
        burst.iter().all(Result::is_ok),
        "every burst send must succeed: {:?}",
        describe(&burst)
    );
    assert!(
        paced.iter().all(Result::is_ok),
        "audio after the burst must keep flowing: {:?}",
        describe(&paced)
    );
    // Before the fix at most the first ten frames could ever reach Bob.
    assert!(
        received >= (BURST_FRAMES + PACED_FRAMES) * 7 / 10,
        "bob received only {received} of {} frames",
        BURST_FRAMES + PACED_FRAMES
    );
}

#[tokio::test(flavor = "current_thread")]
async fn an_overflowing_burst_refuses_only_the_excess_and_audio_continues() {
    // A zero wait is the old non-waiting `send`; it also proves the Config
    // field reaches the call's audio stream.
    let (burst, paced, received) = run_call(
        Ports {
            alice_sip: 38_150,
            bob_sip: 38_151,
            alice_media: (38_160, 38_179),
            bob_media: (38_180, 38_199),
        },
        Some(Duration::ZERO),
    )
    .await;
    eprintln!("zero wait: bob received {received} frames");

    let (accepted, refused) = burst.split_at(QUEUE_FRAMES);
    assert!(
        accepted.iter().all(Result::is_ok),
        "the queue's nine frames are accepted: {:?}",
        describe(&burst)
    );
    assert!(
        refused
            .iter()
            .all(|result| matches!(result, Err(SessionError::Timeout(_)))),
        "frames that find the queue full are refused as a typed overload: {:?}",
        describe(&burst)
    );
    assert!(
        paced.iter().all(Result::is_ok),
        "the overload must not end outbound audio for the call: {:?}",
        describe(&paced)
    );
    assert!(
        received >= (QUEUE_FRAMES + PACED_FRAMES) * 7 / 10,
        "bob received only {received} of {} frames",
        QUEUE_FRAMES + PACED_FRAMES
    );
}
