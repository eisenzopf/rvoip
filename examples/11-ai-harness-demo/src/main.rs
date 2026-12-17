//! A voice agent on a live rvoip call, with a scripted caller and scripted
//! speech providers, and a self-check of what happened.
//!
//! `agent.rs` is the part to read first: it is what you write. `speech.rs`
//! stands in for ASR and TTS providers, and this file for the phone call and
//! the caller.

mod agent;
mod speech;
mod trace;

use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use rvoip_core::adapter::AdapterEvent;
use rvoip_core::events::Event;
use rvoip_core::stream::MediaFrame;
use rvoip_core::AiAttachOptions;
use rvoip_harness::{AiTerminalOutcome, RecordingSink, ToolOutcomeKind, VecRecordingSink};
use rvoip_testkit::{accepted_inbound_call, AcceptedCall};
use rvoip_vcon::{Party, VconBuilder};
use tokio::sync::{mpsc, watch};

use agent::{Line, ParcelDesk, ParcelSystem};
use speech::{ScriptedAsr, ToneTts};
use trace::{Moment, Trace};

type AnyError = Box<dyn std::error::Error + Send + Sync>;

#[tokio::main]
async fn main() -> ExitCode {
    match run().await {
        Ok(()) => {
            println!("PASS: the agent handled the whole call");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("FAIL: {error}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<(), AnyError> {
    // An answered call, without a network. A SIP, WebRTC or other adapter
    // gives your application the same `connection_id`.
    let call = accepted_inbound_call(None).await;
    let mut events = call.orch.subscribe_events();
    let trace = Arc::new(Trace::new());

    // Register the providers once; attach the agent to each call.
    let (asr, lines) = ScriptedAsr::new();
    let (finished, mut conversations) = mpsc::unbounded_channel();
    let desk = ParcelDesk {
        trace: Arc::clone(&trace),
        finished,
    };
    let tts = ToneTts {
        trace: Arc::clone(&trace),
    };
    let tools = ParcelSystem {
        trace: Arc::clone(&trace),
    };
    call.orch
        .register_asr_provider("parcel-desk", Arc::new(asr));
    call.orch
        .register_tts_provider("parcel-desk", Arc::new(tts));
    call.orch
        .register_dialog_provider("parcel-desk", Arc::new(desk));
    let (line, recording) = open_line(&call)?;
    call.orch
        .attach_ai(
            call.connection_id.clone(),
            AiAttachOptions::new("parcel-desk")
                .with_agent_version("1")
                .with_tools(Arc::new(tools)),
        )
        .await?;

    let caller = Caller {
        call: &call,
        trace: &trace,
        lines,
        heard_frames: line,
    };
    caller.follow_script().await?;

    let conversation = tokio::time::timeout(Duration::from_secs(5), conversations.recv())
        .await?
        .ok_or("the agent kept no conversation")?;
    let report = events_to_the_end(&mut events).await?;
    let audio = recording.close().await?;
    // The line carries G.711: 8 bytes a millisecond.
    let recorded_ms = audio.bytes_written / 8;
    println!("recording: {} bytes, {recorded_ms} ms", audio.bytes_written);
    write_vcon(&conversation, recorded_ms);

    check(&trace.moments(), &conversation, &report)
}

/// The caller's side of the line: silence in, as any phone sends, and the
/// agent's audio out, which is recorded and counted.
fn open_line(
    call: &AcceptedCall,
) -> Result<(watch::Receiver<u64>, Arc<VecRecordingSink>), AnyError> {
    let silence = call.stream.inbound_sender();
    let stream = Arc::clone(&call.stream);
    tokio::spawn(async move {
        let mut every = tokio::time::interval(Duration::from_millis(20));
        let mut timestamp = 0_u32;
        loop {
            every.tick().await;
            if silence
                .send(stream.frame(vec![0xff_u8; 160], timestamp))
                .await
                .is_err()
            {
                return;
            }
            timestamp = timestamp.wrapping_add(160);
        }
    });

    let mut outbound = call.stream.take_outbound().ok_or("the line is in use")?;
    let recording = Arc::new(VecRecordingSink::new("memory://parcel-desk.pcmu"));
    let sink = Arc::clone(&recording);
    let (heard, heard_frames) = watch::channel(0);
    tokio::spawn(async move {
        while let Some(frame) = outbound.recv().await {
            let frame: MediaFrame = frame;
            if sink.write(frame).await.is_err() {
                return;
            }
            heard.send_modify(|frames| *frames += 1);
        }
    });
    Ok((heard_frames, recording))
}

struct Caller<'a> {
    call: &'a AcceptedCall,
    trace: &'a Trace,
    lines: mpsc::UnboundedSender<String>,
    heard_frames: watch::Receiver<u64>,
}

impl Caller<'_> {
    async fn follow_script(mut self) -> Result<(), AnyError> {
        self.hear_all("Hello").await?;
        self.say("Hi, it is order 4417.")?;

        // The agent says "One moment" while the tool runs, then answers. Cut
        // the answer off after about half a second.
        self.hear_start("Your parcel arrives").await?;
        self.say("Can it come on Wednesday instead?")?;

        self.hear_all("I can move order").await?;
        self.press('1').await?;

        self.hear_all("Done").await?;
        self.say("Thanks, bye.")?;
        self.trace
            .until("the agent ends", |m| matches!(m, Moment::Closed(_)))
            .await?;
        Ok(())
    }

    fn say(&self, text: &str) -> Result<(), AnyError> {
        self.trace.add(Moment::CallerSaid(text.into()));
        Ok(self.lines.send(text.into())?)
    }

    async fn press(&self, digit: char) -> Result<(), AnyError> {
        self.trace.add(Moment::KeyPressed(digit));
        let key = AdapterEvent::Dtmf {
            connection_id: self.call.connection_id.clone(),
            digits: digit.to_string(),
            duration_ms: 100,
        };
        Ok(self.call.events.send(key).await?)
    }

    async fn hear_all(&self, start: &str) -> Result<(), AnyError> {
        self.trace
            .until(
                start,
                |m| matches!(m, Moment::AgentFinished(text) if text.starts_with(start)),
            )
            .await?;
        Ok(())
    }

    async fn hear_start(&mut self, start: &str) -> Result<(), AnyError> {
        self.trace
            .until(
                start,
                |m| matches!(m, Moment::AgentSpeaks(text) if text.starts_with(start)),
            )
            .await?;
        let enough = *self.heard_frames.borrow() + 25;
        tokio::time::timeout(
            Duration::from_secs(20),
            self.heard_frames.wait_for(|frames| *frames >= enough),
        )
        .await??;
        Ok(())
    }
}

/// What rvoip reported about the agent.
#[derive(Default)]
struct Report {
    joined_as_participant: bool,
    tools_completed: usize,
    outcome: Option<AiTerminalOutcome>,
}

async fn events_to_the_end(
    events: &mut tokio::sync::broadcast::Receiver<Event>,
) -> Result<Report, AnyError> {
    let mut report = Report::default();
    while report.outcome.is_none() {
        match tokio::time::timeout(Duration::from_secs(5), events.recv()).await?? {
            Event::AiAttached { participant_id, .. } => {
                report.joined_as_participant = participant_id.is_some();
            }
            Event::AiToolCompleted {
                outcome: ToolOutcomeKind::Completed,
                ..
            } => report.tools_completed += 1,
            Event::AiTerminated { outcome, .. } => report.outcome = Some(outcome),
            _ => {}
        }
    }
    Ok(report)
}

/// Keep the conversation as a vCon, the standard record of one.
fn write_vcon(conversation: &[Line], recorded_ms: u64) {
    let mut builder = VconBuilder::new().subject("Parcel desk call");
    let caller = builder.party(Party {
        name: Some("Caller".into()),
        kind: Some("person".into()),
        ..Party::default()
    });
    let agent = builder.party(Party {
        name: Some("Parcel desk".into()),
        kind: Some("bot".into()),
        ..Party::default()
    });
    for line in conversation {
        builder = match line {
            Line::Caller(text) => builder.text(Utc::now(), caller, text.clone()),
            Line::Agent { text, .. } => builder.text(Utc::now(), agent, text.clone()),
        };
    }
    let vcon = builder
        .recording(
            Utc::now(),
            recorded_ms as f64 / 1_000.0,
            vec![caller, agent],
            "audio/basic",
        )
        .build();
    println!("vcon: {} with {} dialogs", vcon.uuid, vcon.dialog.len());
}

/// Fail unless everything the example is meant to show took place.
fn check(moments: &[Moment], conversation: &[Line], report: &Report) -> Result<(), AnyError> {
    let at = |wanted: &dyn Fn(&Moment) -> bool| moments.iter().position(wanted);
    let finished =
        |start: &str| at(&|m| matches!(m, Moment::AgentFinished(text) if text.starts_with(start)));
    let in_order = |first: Option<usize>, then: Option<usize>| matches!((first, then), (Some(a), Some(b)) if a < b);
    let interrupted: Vec<_> = moments
        .iter()
        .filter_map(|m| match m {
            Moment::Interrupted { text, played_ms } => Some((text.as_str(), *played_ms)),
            _ => None,
        })
        .collect();

    let checks = [
        (
            "the agent greeted the caller first",
            matches!(moments.first(), Some(Moment::AgentSpeaks(text)) if text.starts_with("Hello")),
        ),
        (
            "the tool started while the agent was still speaking",
            in_order(
                at(&|m| *m == Moment::ToolStarted("find_order".into())),
                finished("One moment"),
            ),
        ),
        (
            "the caller cut off one reply, part of which was heard",
            matches!(interrupted[..], [(text, played_ms)]
                if text.starts_with("Your parcel arrives") && played_ms >= 400)
                && finished("Your parcel arrives").is_none(),
        ),
        (
            "the agent's history says which reply was cut off",
            conversation
                .iter()
                .filter(|line| {
                    matches!(line, Line::Agent { cut_off_after_ms: Some(_), text }
                        if text.starts_with("Your parcel arrives"))
                })
                .count()
                == 1,
        ),
        (
            "the agent remembered the order number",
            finished("I can move order 4417").is_some(),
        ),
        (
            "the key moved the delivery",
            in_order(
                at(&|m| *m == Moment::KeyPressed('1')),
                at(&|m| *m == Moment::ToolDone("move_delivery".into())),
            ) && finished("Done. Your parcel now arrives on Wednesday").is_some(),
        ),
        (
            "rvoip reported both tool calls and the agent's Participant",
            report.tools_completed == 2 && report.joined_as_participant,
        ),
        (
            "the agent ended the conversation, and was closed once",
            report.outcome == Some(AiTerminalOutcome::Ended)
                && moments
                    .iter()
                    .filter(|m| matches!(m, Moment::Closed(_)))
                    .eq([&Moment::Closed(AiTerminalOutcome::Ended)]),
        ),
    ];
    let mut failed = 0;
    for (what, passed) in checks {
        println!("{} {what}", if passed { "ok  " } else { "FAIL" });
        failed += usize::from(!passed);
    }
    match failed {
        0 => Ok(()),
        _ => Err(format!("{failed} of {} checks failed", checks.len()).into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread")]
    async fn the_example_passes_its_own_check() {
        run().await.expect("self-check");
    }

    #[test]
    fn the_check_fails_when_nothing_happened() {
        assert!(check(&[], &[], &Report::default()).is_err());
    }
}
