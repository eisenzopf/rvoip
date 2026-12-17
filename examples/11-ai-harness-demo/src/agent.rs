//! The agent: what you would write for your own application.
//!
//! It answers for a parcel service. It looks an order up, reads out the
//! delivery day, and can move it to another day.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use rvoip_core::error::Result;
use rvoip_harness::{
    AiTerminalOutcome, AsrResult, DialogAction, DialogContext, DialogInput, DialogInputEvent,
    DialogInputKind, DialogProvider, DialogSession, InterruptedReply, Speech, ToolCall,
    ToolContext, ToolExecutor, ToolOutcome, ToolResult,
};
use serde_json::json;
use tokio::sync::mpsc;

use crate::trace::{Moment, Trace};

/// One line of the conversation, as the agent remembers it.
#[derive(Clone, Debug)]
pub enum Line {
    Caller(String),
    Agent {
        text: String,
        /// How much the caller heard, if they cut it off.
        cut_off_after_ms: Option<u64>,
    },
}

/// Opens one [`ParcelAgent`] for each call.
pub struct ParcelDesk {
    pub trace: Arc<Trace>,
    /// Gets each call's conversation when the call is over.
    pub finished: mpsc::UnboundedSender<Vec<Line>>,
}

#[async_trait]
impl DialogProvider for ParcelDesk {
    async fn open(&self, _context: DialogContext) -> Result<Box<dyn DialogSession>> {
        Ok(Box::new(ParcelAgent {
            trace: Arc::clone(&self.trace),
            finished: self.finished.clone(),
            history: Vec::new(),
            order: None,
            moving_to: None,
        }))
    }

    fn supports_input(&self, kind: DialogInputKind) -> bool {
        kind == DialogInputKind::Dtmf
    }
}

/// One call. rvoip never overlaps calls to it, so plain fields are enough.
struct ParcelAgent {
    trace: Arc<Trace>,
    finished: mpsc::UnboundedSender<Vec<Line>>,
    /// What you would send to a language model.
    history: Vec<Line>,
    /// The order this call is about, once the caller has said it.
    order: Option<String>,
    /// The day the caller asked for and has not confirmed yet.
    moving_to: Option<&'static str>,
}

impl ParcelAgent {
    fn remember(&mut self, text: &str) {
        self.history.push(Line::Agent {
            text: text.into(),
            cut_off_after_ms: None,
        });
    }

    fn say(&mut self, text: impl Into<String>) -> DialogAction {
        let text = text.into();
        self.remember(&text);
        DialogAction::Say { text, voice: None }
    }
}

#[async_trait]
impl DialogSession for ParcelAgent {
    async fn start(&mut self) -> Result<DialogAction> {
        Ok(self.say("Hello, this is the parcel desk. What is your order number?"))
    }

    async fn turn(&mut self, transcript: &AsrResult) -> Result<DialogAction> {
        let heard = &transcript.text;
        self.history.push(Line::Caller(heard.clone()));

        // A real agent asks a language model what to do here.
        let digits: String = heard.chars().filter(char::is_ascii_digit).collect();
        if !digits.is_empty() {
            let wait = format!("One moment while I look up order {digits}.");
            self.remember(&wait);
            let call = ToolCall::new("lookup-1", "find_order", json!({ "order": digits }));
            self.order = Some(digits);
            return Ok(DialogAction::CallTools {
                calls: vec![call],
                say: Some(Speech::new(wait)),
            });
        }
        if heard.contains("Wednesday") {
            // The caller did not repeat the number; the session has it.
            let Some(order) = self.order.clone() else {
                return Ok(self.say("Which order do you mean?"));
            };
            self.moving_to = Some("Wednesday");
            return Ok(self.say(format!(
                "I can move order {order} to Wednesday. Press 1 to confirm, or 2 to leave it."
            )));
        }
        if heard.contains("bye") {
            return Ok(DialogAction::End);
        }
        Ok(self.say("Sorry, I did not get that."))
    }

    async fn on_input(&mut self, input: &DialogInput) -> Result<DialogAction> {
        let DialogInputEvent::Dtmf { digit, .. } = input.event else {
            return Ok(DialogAction::Listen);
        };
        match (digit, self.moving_to.take(), self.order.clone()) {
            ('1', Some(day), Some(order)) => Ok(DialogAction::CallTools {
                calls: vec![ToolCall::new(
                    "move-1",
                    "move_delivery",
                    json!({ "order": order, "day": day }),
                )],
                say: None,
            }),
            (_, Some(_), _) => Ok(self.say("All right, I have left it as it is.")),
            _ => Ok(DialogAction::Listen),
        }
    }

    async fn on_tool_results(&mut self, results: Vec<ToolResult>) -> Result<DialogAction> {
        // One result for each call, in order; this agent asks one at a time.
        let Some(ToolResult { name, outcome, .. }) = results.into_iter().next() else {
            return Ok(DialogAction::Listen);
        };
        let ToolOutcome::Completed(value) = outcome else {
            // It failed, timed out or was cancelled.
            return Ok(self.say("I cannot reach our system right now. Please try again later."));
        };
        let day = value["day"].as_str().unwrap_or("an unknown day").to_owned();
        Ok(match name.as_str() {
            "find_order" => self.say(format!(
                "Your parcel arrives on {day} between two and four in the afternoon. The driver \
                 will ring the bell once, wait for two minutes, and then leave the parcel with \
                 the neighbour you named when you placed the order."
            )),
            _ => self.say(format!("Done. Your parcel now arrives on {day}.")),
        })
    }

    /// Correct the history, so the agent does not assume that the caller knows
    /// what they never heard.
    fn reply_interrupted(&mut self, reply: InterruptedReply) {
        self.trace.add(Moment::Interrupted {
            text: reply.text.clone(),
            played_ms: reply.played_ms,
        });
        let cut = self.history.iter_mut().rev().find_map(|line| match line {
            Line::Agent {
                text,
                cut_off_after_ms,
            } if *text == reply.text => Some(cut_off_after_ms),
            _ => None,
        });
        if let Some(cut) = cut {
            *cut = Some(reply.played_ms);
        }
    }

    async fn close(&mut self, outcome: AiTerminalOutcome) {
        self.trace.add(Moment::Closed(outcome));
        let _ = self.finished.send(std::mem::take(&mut self.history));
    }
}

/// The agent's tools. rvoip runs them, with a time limit, while the agent
/// speaks.
pub struct ParcelSystem {
    pub trace: Arc<Trace>,
}

#[async_trait]
impl ToolExecutor for ParcelSystem {
    async fn call(&self, _context: &ToolContext, call: &ToolCall) -> ToolOutcome {
        self.trace.add(Moment::ToolStarted(call.name.clone()));
        // A real one calls your service. The language model chose the name and
        // the arguments, so check both.
        tokio::time::sleep(Duration::from_millis(150)).await;
        let known = call.arguments["order"] == "4417";
        let outcome = match call.name.as_str() {
            "find_order" if known => ToolOutcome::Completed(json!({ "day": "Tuesday" })),
            "move_delivery" if known => {
                ToolOutcome::Completed(json!({ "day": call.arguments["day"] }))
            }
            _ => ToolOutcome::failed("unknown tool or order"),
        };
        self.trace.add(Moment::ToolDone(call.name.clone()));
        outcome
    }
}
