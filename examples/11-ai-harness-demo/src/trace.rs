//! What happened during the call, in order. The scripted caller waits on it,
//! and the self-check reads it.

use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use rvoip_harness::AiTerminalOutcome;
use tokio::sync::watch;

#[derive(Clone, Debug, PartialEq)]
pub enum Moment {
    CallerSaid(String),
    KeyPressed(char),
    AgentSpeaks(String),
    AgentFinished(String),
    Interrupted { text: String, played_ms: u64 },
    ToolStarted(String),
    ToolDone(String),
    Closed(AiTerminalOutcome),
}

pub struct Trace {
    began: Instant,
    moments: Mutex<Vec<Moment>>,
    count: watch::Sender<usize>,
}

impl Trace {
    pub fn new() -> Self {
        Self {
            began: Instant::now(),
            moments: Mutex::default(),
            count: watch::Sender::new(0),
        }
    }

    pub fn add(&self, moment: Moment) {
        let mut moments = self.moments.lock().unwrap_or_else(PoisonError::into_inner);
        println!("{:>6} ms  {moment:?}", self.began.elapsed().as_millis());
        moments.push(moment);
        self.count.send_replace(moments.len());
    }

    pub fn moments(&self) -> Vec<Moment> {
        self.moments
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Wait until a moment matches.
    pub async fn until(&self, what: &str, matches: impl Fn(&Moment) -> bool) -> Result<(), String> {
        let mut count = self.count.subscribe();
        let found = async {
            while !self.moments().iter().any(&matches) {
                // The sender is `self`, so it cannot close.
                let _ = count.changed().await;
            }
        };
        tokio::time::timeout(Duration::from_secs(20), found)
            .await
            .map_err(|_| format!("timed out waiting until {what}"))
    }
}
