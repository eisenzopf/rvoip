//! Per-segment transcription: the options, the segment, and the state a run
//! keeps to number its segments.
//!
//! A run started with [`Orchestrator::start_transcription_with`]
//! (crate::Orchestrator::start_transcription_with) emits
//! [`Event::TranscriptSegment`](crate::events::Event::TranscriptSegment)
//! rather than `TranscriptTurn`. Its legs, one per Connection, run on the same
//! pump as the older starts. See [`Event`](crate::events::Event) for the run's
//! events and their order.

use crate::events::{Event, TranscriptionFailure};
use crate::harness::AsrSegment;
use crate::ids::{ConnectionId, ParticipantId, SessionId, StreamId, TranscriptionId};
use chrono::{DateTime, Utc};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;

/// What a run asks of its ASR provider.
///
/// Built with setters, so new options can be added without a breaking
/// change. The default asks for no language or model override and for final
/// results only.
#[derive(Clone, Default)]
#[non_exhaustive]
pub struct TranscriptionOptions {
    language: Option<String>,
    model: Option<String>,
    partial_results: bool,
}

impl TranscriptionOptions {
    /// The default options: no language or model override, final results only.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Ask the provider for this language.
    #[must_use]
    pub fn with_language(mut self, language: impl Into<String>) -> Self {
        self.language = Some(language.into());
        self
    }

    /// Ask the provider for this model.
    #[must_use]
    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }

    /// Emit partial results as well as final ones. A partial result is one
    /// update of a segment; the segment's last update is its final result.
    /// Off by default: only final results are emitted.
    #[must_use]
    pub fn with_partial_results(mut self, partial_results: bool) -> Self {
        self.partial_results = partial_results;
        self
    }

    /// The requested language, if any.
    #[must_use]
    pub fn language(&self) -> Option<&str> {
        self.language.as_deref()
    }

    /// The requested model, if any.
    #[must_use]
    pub fn model(&self) -> Option<&str> {
        self.model.as_deref()
    }

    /// Whether partial results are emitted.
    #[must_use]
    pub fn partial_results(&self) -> bool {
        self.partial_results
    }
}

impl fmt::Debug for TranscriptionOptions {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TranscriptionOptions")
            .field("language_present", &self.language.is_some())
            .field("model_present", &self.model.is_some())
            .field("partial_results", &self.partial_results)
            .finish()
    }
}

/// A label for the side of a call a speaker is on. It is a label only: a
/// segment's identity is its [`ParticipantId`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum SpeakerRole {
    /// The party that placed the call.
    Caller,
    /// The party that answered it.
    User,
}

impl SpeakerRole {
    /// Stable lowercase name, used by the cross-crate projection.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Caller => "caller",
            Self::User => "user",
        }
    }
}

/// One result of a transcription run.
///
/// A segment is identified within its run by `segment_id`. Its updates share
/// that id and count up in `revision`; the update with `is_final` set is the
/// segment's last. `seq` orders all the segments of a run: it is unique and
/// increases in emission order across every leg.
///
/// `text` is the transcript and is redacted in `Debug`.
#[derive(Clone)]
#[non_exhaustive]
pub struct TranscriptSegment {
    pub transcription_id: TranscriptionId,
    /// Position of this event in the run's order; starts at 1.
    pub seq: u64,
    /// Unique within the run; starts at 1.
    pub segment_id: u64,
    /// 0 for the first update of a segment, then counting up.
    pub revision: u32,
    pub is_final: bool,
    pub participant_id: ParticipantId,
    /// A label only; `None` until a target or authorizer supplies it.
    pub role: Option<SpeakerRole>,
    pub session_id: Option<SessionId>,
    pub connection_id: ConnectionId,
    pub stream_id: StreamId,
    pub text: String,
    /// When the speech started. When `start_is_estimated`, this is the time
    /// the result arrived, which is later than the speech.
    pub started_at: DateTime<Utc>,
    pub start_is_estimated: bool,
    pub duration: Option<Duration>,
    pub confidence: f32,
    pub language: Option<String>,
    /// The ASR provider that produced the segment. Absent for a segment
    /// produced by something other than an ASR provider.
    pub provider: Option<String>,
    /// The model that produced the segment, when known.
    pub model: Option<String>,
}

impl fmt::Debug for TranscriptSegment {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TranscriptSegment")
            .field("transcription_id", &self.transcription_id)
            .field("seq", &self.seq)
            .field("segment_id", &self.segment_id)
            .field("revision", &self.revision)
            .field("is_final", &self.is_final)
            .field("participant_id", &self.participant_id)
            .field("role", &self.role)
            .field("session_present", &self.session_id.is_some())
            .field("connection_id", &self.connection_id)
            .field("stream_id", &self.stream_id)
            .field("text_bytes", &self.text.len())
            .field("started_at", &self.started_at)
            .field("start_is_estimated", &self.start_is_estimated)
            .field("duration", &self.duration)
            .field("confidence", &self.confidence)
            .field("language_present", &self.language.is_some())
            .field("provider", &self.provider)
            .field("model_present", &self.model.is_some())
            .finish()
    }
}

/// Why a leg or a run ended.
///
/// `Failed` carries the same typed reason as
/// [`Event::TranscriptionFailed`]: no provider or transcript text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum TranscriptionEndReason {
    /// [`Orchestrator::stop_transcription`](crate::Orchestrator::stop_transcription).
    Stopped,
    /// The orchestrator is draining its transcriptions.
    Drained,
    /// The leg's audio ended: its Connection's media ended, or it was
    /// retired from the run.
    AudioEnded,
    /// The leg failed; see [`TranscriptionFailure`].
    Failed(TranscriptionFailure),
}

impl TranscriptionEndReason {
    /// Stable lowercase name, used by the cross-crate projection.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stopped => "stopped",
            Self::Drained => "drained",
            Self::AudioEnded => "audio_ended",
            Self::Failed(failure) => failure.as_str(),
        }
    }
}

/// The part of a leg's identity that a segment needs.
#[derive(Clone)]
pub(crate) struct LegContext {
    pub connection_id: ConnectionId,
    pub participant_id: ParticipantId,
    pub session_id: Option<SessionId>,
}

/// A leg's own record of the segment it is in. Owned by the leg's pump, so
/// a leg's revisions follow only that leg's results.
#[derive(Default)]
pub(crate) struct LegSegmenter {
    open: Option<(u64, u32)>,
}

#[derive(Default)]
struct RunState {
    /// Set once `TranscriptionStarted` has been emitted.
    announced: bool,
    /// Set once the run has emitted its end. Nothing is emitted after it.
    closed: bool,
    last_seq: u64,
    next_segment_id: u64,
    next_leg: u64,
    /// The first reason the run was asked to stop, drain or end. Once set, no
    /// leg is admitted.
    cancel_reason: Option<TranscriptionEndReason>,
    /// Admitted legs that have not been reported as ended, by leg key.
    live: HashMap<u64, (ConnectionId, ParticipantId)>,
    /// Live legs that are current: not retired by a handoff.
    current: HashMap<u64, ConnectionId>,
    /// Handoff targets whose stream is being opened.
    opening: usize,
    /// The failure of a current leg. For a Connection run it is the run's
    /// reason. Cleared when that leg is retired by a handoff.
    current_failure: Option<(ConnectionId, TranscriptionEndReason)>,
    /// Each Connection's recorded reason, set before the leg is signalled.
    leg_reasons: HashMap<ConnectionId, TranscriptionEndReason>,
    /// Connections whose open has already been reported as failed.
    open_failures: HashSet<ConnectionId>,
}

/// Record a leg's reason, and whether it is the failure a Connection run
/// reports. Only a current leg's failure counts.
fn note_reason_locked(
    state: &mut RunState,
    connection_id: &ConnectionId,
    reason: TranscriptionEndReason,
    current: bool,
    per_member: bool,
) {
    if let TranscriptionEndReason::Failed(_) = reason {
        // The first failure of a leg is the one reported.
        if !matches!(
            state.leg_reasons.get(connection_id),
            Some(TranscriptionEndReason::Failed(_))
        ) {
            state.leg_reasons.insert(connection_id.clone(), reason);
        }
        if current && !per_member && state.current_failure.is_none() {
            state.current_failure = Some((connection_id.clone(), reason));
        }
    } else {
        state
            .leg_reasons
            .entry(connection_id.clone())
            .or_insert(reason);
    }
}

/// The shared state of one per-segment run: its numbering, its live legs, and
/// why it ends.
pub(crate) struct SegmentRun {
    pub transcription_id: TranscriptionId,
    pub provider: String,
    pub options: TranscriptionOptions,
    /// Whether the run covers Session members, each with a leg, rather than
    /// one Connection. A member's ended audio ends only its own leg.
    per_member: bool,
    state: Mutex<RunState>,
    legs_idle: Notify,
}

impl SegmentRun {
    pub fn new(
        transcription_id: TranscriptionId,
        provider: String,
        options: TranscriptionOptions,
        per_member: bool,
    ) -> Self {
        Self {
            transcription_id,
            provider,
            options,
            per_member,
            state: Mutex::new(RunState {
                next_segment_id: 1,
                ..RunState::default()
            }),
            legs_idle: Notify::new(),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, RunState> {
        self.state.lock().expect("transcription run lock poisoned")
    }

    /// Mark the run started and emit its start event, under the run's lock
    /// so no segment is emitted before it. Returns `false` if the run was
    /// already announced or is ending: a run torn down while it starts is not
    /// announced, so it never has a start without an end.
    pub fn announce(&self, emit: impl FnOnce(Event)) -> bool {
        let mut state = self.state();
        if state.announced || state.closed || state.cancel_reason.is_some() {
            return false;
        }
        state.announced = true;
        emit(Event::TranscriptionStarted {
            transcription_id: self.transcription_id.clone(),
            at: Utc::now(),
        });
        true
    }

    pub fn is_announced(&self) -> bool {
        self.state().announced
    }

    /// Number a result of `leg` and emit it as a segment, under the run's
    /// lock so that `seq` is in emission order across legs. A partial result
    /// is dropped unless the run asked for partial results, and nothing is
    /// emitted once the run has closed.
    pub fn record(
        &self,
        leg: &mut LegSegmenter,
        context: &LegContext,
        segment: AsrSegment,
        emit: impl FnOnce(Event),
    ) {
        let is_final = segment.result.is_final;
        if !is_final && !self.options.partial_results() {
            return;
        }
        let mut state = self.state();
        if state.closed {
            return;
        }
        let (segment_id, revision) = match leg.open {
            Some((segment_id, revision)) => (segment_id, revision + 1),
            None => {
                let segment_id = state.next_segment_id;
                state.next_segment_id += 1;
                (segment_id, 0)
            }
        };
        leg.open = if is_final {
            None
        } else {
            Some((segment_id, revision))
        };
        state.last_seq += 1;
        let seq = state.last_seq;
        let started_at = segment.started_at;
        let event = TranscriptSegment {
            transcription_id: self.transcription_id.clone(),
            seq,
            segment_id,
            revision,
            is_final,
            participant_id: context.participant_id.clone(),
            role: None,
            session_id: context.session_id.clone(),
            connection_id: context.connection_id.clone(),
            stream_id: segment.result.stream_id.clone(),
            text: segment.result.text.clone(),
            started_at: started_at.unwrap_or_else(Utc::now),
            start_is_estimated: started_at.is_none(),
            duration: segment.duration,
            confidence: segment.result.confidence,
            language: segment
                .language
                .or_else(|| self.options.language().map(str::to_string)),
            provider: Some(self.provider.clone()),
            model: segment
                .model
                .or_else(|| self.options.model().map(str::to_string)),
        };
        emit(Event::TranscriptSegment(Box::new(event)));
    }

    /// Admit a leg, which then counts as live and current until it ends or a
    /// handoff retires it. Returns its key, or `None` once the run is ending:
    /// the caller then closes its stream and emits nothing for the leg.
    pub fn admit_leg(&self, context: &LegContext) -> Option<u64> {
        let mut state = self.state();
        if state.closed || state.cancel_reason.is_some() {
            return None;
        }
        state.next_leg += 1;
        let key = state.next_leg;
        state.leg_reasons.remove(&context.connection_id);
        state.live.insert(
            key,
            (
                context.connection_id.clone(),
                context.participant_id.clone(),
            ),
        );
        state.current.insert(key, context.connection_id.clone());
        Some(key)
    }

    /// A leg that never ran stops counting. It emits nothing.
    pub fn release_leg(&self, key: u64) {
        {
            let mut state = self.state();
            state.live.remove(&key);
            state.current.remove(&key);
        }
        self.legs_idle.notify_waiters();
    }

    /// End leg `key` with `reason`, emitting its end unless the run has
    /// already closed it. Returns whether the leg's failure ends its
    /// Connection run: it was the last current leg, no handoff target is
    /// opening, and the run is not already ending.
    pub fn leg_ended(
        &self,
        key: u64,
        reason: TranscriptionEndReason,
        emit: impl FnOnce(Event),
    ) -> bool {
        let ends_run = {
            let mut state = self.state();
            let was_current = state.current.remove(&key).is_some();
            let Some((connection_id, participant_id)) = state.live.remove(&key) else {
                // Already closed out, or never admitted: its end is reported.
                return false;
            };
            note_reason_locked(
                &mut state,
                &connection_id,
                reason,
                was_current,
                self.per_member,
            );
            let ends_run = !self.per_member
                && matches!(reason, TranscriptionEndReason::Failed(_))
                && was_current
                && state.current.is_empty()
                && state.opening == 0
                && state.cancel_reason.is_none()
                && !state.closed;
            emit(Event::TranscriptionLegEnded {
                transcription_id: self.transcription_id.clone(),
                participant_id,
                connection_id,
                reason,
                at: Utc::now(),
            });
            ends_run
        };
        self.legs_idle.notify_waiters();
        ends_run
    }

    /// Report a handoff target or Session member whose stream never opened.
    /// It had no segments and no leg in the run.
    pub fn report_unopened(
        &self,
        context: &LegContext,
        reason: TranscriptionEndReason,
        emit: impl FnOnce(Event),
    ) {
        let state = self.state();
        if state.closed {
            return;
        }
        emit(Event::TranscriptionLegEnded {
            transcription_id: self.transcription_id.clone(),
            participant_id: context.participant_id.clone(),
            connection_id: context.connection_id.clone(),
            reason,
            at: Utc::now(),
        });
    }

    /// A handoff is moving the run's audio from `connection_id` to a new
    /// device. The retired leg no longer decides the run's end or reason; it
    /// reports its own end.
    pub fn retire_leg(&self, connection_id: &ConnectionId) {
        {
            let mut state = self.state();
            state.current.retain(|_, current| current != connection_id);
            if matches!(&state.current_failure, Some((failed, _)) if failed == connection_id) {
                state.current_failure = None;
            }
            state
                .leg_reasons
                .entry(connection_id.clone())
                .or_insert(TranscriptionEndReason::AudioEnded);
        }
        self.legs_idle.notify_waiters();
    }

    /// A handoff target starts opening its stream.
    pub fn begin_open(&self) {
        self.state().opening += 1;
    }

    /// A handoff move has finished: its target opened or failed, or the move
    /// was abandoned. Returns the reason a Connection run ends for, if it now
    /// has no live leg and nothing opening: its current failure, else the
    /// audio ending. `None` when the run goes on.
    pub fn end_open(&self) -> Option<TranscriptionEndReason> {
        let mut state = self.state();
        state.opening -= 1;
        if self.per_member
            || state.closed
            || state.cancel_reason.is_some()
            || state.opening > 0
            || !state.current.is_empty()
        {
            return None;
        }
        Some(Self::run_end_reason_locked(&state, self.per_member))
    }

    /// Wait, for at most `limit`, until every admitted leg has ended. Returns
    /// whether they all had. A leg that has not ended by then is closed out
    /// by [`Self::close`].
    pub async fn wait_legs_idle(&self, limit: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + limit;
        loop {
            // Created before the check, so a leg that ends in between still
            // wakes this wait.
            let idle = self.legs_idle.notified();
            if self.state().live.is_empty() {
                return true;
            }
            if tokio::time::timeout_at(deadline, idle).await.is_err() {
                return false;
            }
        }
    }

    /// Record that the run is being asked to end for `reason`. The first
    /// reason recorded is kept, and from then no leg is admitted.
    pub fn note_cancel(&self, reason: TranscriptionEndReason) {
        self.state().cancel_reason.get_or_insert(reason);
    }

    /// Whether the run has begun to end.
    pub fn is_ending(&self) -> bool {
        let state = self.state();
        state.cancel_reason.is_some() || state.closed
    }

    /// Record that `connection_id`'s open failed. Returns `true` the first
    /// time for a Connection, so a coverage retry that fails again reports
    /// nothing new.
    pub fn note_open_failure(&self, connection_id: &ConnectionId) -> bool {
        self.state().open_failures.insert(connection_id.clone())
    }

    /// Record `reason` for a Connection's leg, from its pump.
    pub fn note_leg_reason(&self, connection_id: &ConnectionId, reason: TranscriptionEndReason) {
        let mut state = self.state();
        let current = state
            .current
            .values()
            .any(|current| current == connection_id);
        note_reason_locked(&mut state, connection_id, reason, current, self.per_member);
    }

    /// The reason to report for a leg that is ending: its recorded failure,
    /// else why the run is ending, else the audio ending.
    pub fn leg_end_reason(&self, connection_id: &ConnectionId) -> TranscriptionEndReason {
        let state = self.state();
        state
            .leg_reasons
            .get(connection_id)
            .copied()
            .or(state.cancel_reason)
            .unwrap_or(TranscriptionEndReason::AudioEnded)
    }

    /// The reason to report for the run's end. For a Connection run, its
    /// current leg's failure, if it had one. Otherwise the first reason the
    /// run was asked to end for: a stop, a drain, or the end of its audio.
    #[cfg(test)]
    pub fn run_end_reason(&self) -> TranscriptionEndReason {
        Self::run_end_reason_locked(&self.state(), self.per_member)
    }

    fn run_end_reason_locked(state: &RunState, per_member: bool) -> TranscriptionEndReason {
        if !per_member {
            if let Some((_, failure)) = &state.current_failure {
                return *failure;
            }
        }
        state
            .cancel_reason
            .unwrap_or(TranscriptionEndReason::AudioEnded)
    }

    /// Close the run. Any leg still live is reported as ended by a
    /// `TeardownTimedOut` failure, the run's end is emitted once after them if
    /// it was announced, and nothing a leg does afterwards is emitted. Returns
    /// whether the run closed now.
    pub fn close(&self, mut emit: impl FnMut(Event)) -> bool {
        let mut state = self.state();
        if state.closed {
            return false;
        }
        state.closed = true;
        let legs: Vec<_> = state.live.drain().collect();
        // A stuck leg is a failure like an aborted one: if it is current, it
        // is the Connection run's reason.
        let timed_out = TranscriptionEndReason::Failed(TranscriptionFailure::TeardownTimedOut);
        for (key, (connection_id, _)) in &legs {
            let current = state.current.contains_key(key);
            note_reason_locked(
                &mut state,
                connection_id,
                timed_out,
                current,
                self.per_member,
            );
        }
        state.current.clear();
        if state.announced {
            for (_, (connection_id, participant_id)) in legs {
                emit(Event::TranscriptionLegEnded {
                    transcription_id: self.transcription_id.clone(),
                    participant_id,
                    connection_id,
                    reason: TranscriptionEndReason::Failed(TranscriptionFailure::TeardownTimedOut),
                    at: Utc::now(),
                });
            }
            emit(Event::TranscriptionEnded {
                transcription_id: self.transcription_id.clone(),
                reason: Self::run_end_reason_locked(&state, self.per_member),
                last_seq: state.last_seq,
                at: Utc::now(),
            });
        }
        drop(state);
        self.legs_idle.notify_waiters();
        true
    }
}

/// A per-segment leg as its pump receives it: the run, the leg's identity,
/// and, for a leg opened by the start, the gate that lets it run. The gate
/// is `true` once the run has been announced; if the sender is dropped
/// first, the start failed and the leg closes its stream without emitting.
pub(crate) struct SegmentLeg {
    pub run: Arc<SegmentRun>,
    pub context: LegContext,
    pub gate: Option<tokio::sync::watch::Receiver<bool>>,
}

/// Owned by a leg's task, from before the task is spawned. A leg that runs
/// emits its end from [`Self::finish`]. If its task is aborted, or dropped
/// before it ever runs, drop emits the end as a `TeardownTimedOut` failure,
/// when the run was announced, so every announced leg ends once. A leg the
/// run has already closed out emits nothing more.
pub(crate) struct LegEndGuard {
    orchestrator: Arc<crate::orchestrator::Orchestrator>,
    run: Arc<SegmentRun>,
    key: u64,
    connection_id: ConnectionId,
    finished: bool,
}

impl LegEndGuard {
    /// The guard of an admitted leg, which `key` identifies in the run.
    pub fn new(
        orchestrator: Arc<crate::orchestrator::Orchestrator>,
        run: Arc<SegmentRun>,
        key: u64,
        context: &LegContext,
    ) -> Self {
        Self {
            orchestrator,
            run,
            key,
            connection_id: context.connection_id.clone(),
            finished: false,
        }
    }

    /// Emit the leg's end with `reason`. Returns whether this leg's failure
    /// ends its Connection run (see [`SegmentRun::leg_ended`]).
    pub fn finish(&mut self, reason: TranscriptionEndReason) -> bool {
        if self.finished {
            return false;
        }
        self.finished = true;
        self.end(reason)
    }

    /// The leg is not going to run: its run was never announced. It emits no
    /// end and stops counting.
    pub fn release_unrun(&mut self) {
        self.finished = true;
        self.run.release_leg(self.key);
    }

    fn end(&self, reason: TranscriptionEndReason) -> bool {
        self.run
            .leg_ended(self.key, reason, |event| self.orchestrator.emit(event))
    }
}

impl Drop for LegEndGuard {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        self.finished = true;
        if self.run.is_announced() {
            // A failure already recorded for the leg is kept; otherwise the
            // task was aborted past its deadline, or never ran.
            let reason = match self.run.leg_end_reason(&self.connection_id) {
                failed @ TranscriptionEndReason::Failed(_) => failed,
                _ => TranscriptionEndReason::Failed(TranscriptionFailure::TeardownTimedOut),
            };
            // The run is already ending, or has closed this leg; nothing
            // further to decide here.
            self.end(reason);
        } else {
            self.run.release_leg(self.key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::TranscriptionFailure;
    use crate::harness::AsrResult;
    use crate::ids::{ParticipantId, StreamId};

    fn run(per_member: bool) -> SegmentRun {
        SegmentRun::new(
            TranscriptionId::new(),
            "provider".to_string(),
            TranscriptionOptions::new(),
            per_member,
        )
    }

    fn context(connection_id: &ConnectionId) -> LegContext {
        LegContext {
            connection_id: connection_id.clone(),
            participant_id: ParticipantId::new(),
            session_id: None,
        }
    }

    fn failed(failure: TranscriptionFailure) -> TranscriptionEndReason {
        TranscriptionEndReason::Failed(failure)
    }

    #[test]
    fn a_leg_admitted_after_the_run_starts_ending_is_refused() {
        let run = run(false);
        let first = ConnectionId::new();
        let late = ConnectionId::new();
        assert!(run.admit_leg(&context(&first)).is_some());
        run.note_cancel(TranscriptionEndReason::Stopped);
        assert!(
            run.admit_leg(&context(&late)).is_none(),
            "a leg that finishes opening after the run starts ending is refused"
        );
    }

    #[test]
    fn an_open_failure_is_reported_once_per_connection() {
        let run = run(true);
        let connection = ConnectionId::new();
        assert!(
            run.note_open_failure(&connection),
            "the first failure is reported"
        );
        assert!(
            !run.note_open_failure(&connection),
            "a retried open that fails again is not reported again"
        );
        assert!(run.note_open_failure(&ConnectionId::new()));
    }

    #[test]
    fn a_session_runs_leg_failure_is_not_its_reason() {
        let run = run(true);
        let connection = ConnectionId::new();
        let key = run.admit_leg(&context(&connection)).unwrap();
        run.note_leg_reason(&connection, failed(TranscriptionFailure::PushFailed));
        assert!(!run.leg_ended(key, failed(TranscriptionFailure::PushFailed), |_| {}));
        run.note_cancel(TranscriptionEndReason::Stopped);
        assert_eq!(
            run.run_end_reason(),
            TranscriptionEndReason::Stopped,
            "one member's failure does not change why the run was stopped"
        );
    }

    #[test]
    fn a_connection_runs_current_failure_is_its_reason_even_after_a_stop() {
        let run = run(false);
        let connection = ConnectionId::new();
        run.admit_leg(&context(&connection)).unwrap();
        run.note_leg_reason(&connection, failed(TranscriptionFailure::TeardownTimedOut));
        run.note_cancel(TranscriptionEndReason::Stopped);
        assert_eq!(
            run.run_end_reason(),
            failed(TranscriptionFailure::TeardownTimedOut),
            "the current leg's failure is what ended the run"
        );
    }

    #[test]
    fn a_retired_legs_failure_neither_ends_the_run_nor_becomes_its_reason() {
        let run = run(false);
        let source = ConnectionId::new();
        let target = ConnectionId::new();
        run.announce(|_| {});
        let source_key = run.admit_leg(&context(&source)).unwrap();
        run.retire_leg(&source);
        run.begin_open();
        let target_key = run.admit_leg(&context(&target)).unwrap();
        assert!(run.end_open().is_none(), "the target is current");
        assert!(
            !run.leg_ended(
                source_key,
                failed(TranscriptionFailure::CloseFailed),
                |_| {}
            ),
            "a retired leg's failure does not end the run"
        );
        assert_eq!(
            run.run_end_reason(),
            TranscriptionEndReason::AudioEnded,
            "the retired leg's failure is not the run's reason"
        );
        // The target's own failure, as the only current leg, does end it.
        assert!(run.leg_ended(target_key, failed(TranscriptionFailure::PushFailed), |_| {}));
    }

    #[test]
    fn a_failure_while_a_target_opens_does_not_end_the_run() {
        let run = run(false);
        let source = ConnectionId::new();
        run.announce(|_| {});
        let source_key = run.admit_leg(&context(&source)).unwrap();
        run.begin_open();
        assert!(
            !run.leg_ended(source_key, failed(TranscriptionFailure::PushFailed), |_| {}),
            "a handoff target is being opened, so the run goes on"
        );
    }

    #[test]
    fn a_source_that_fails_before_a_handoff_move_starts_does_not_end_the_run() {
        let run = run(false);
        let source = ConnectionId::new();
        let target = ConnectionId::new();
        run.announce(|_| {});
        let source_key = run.admit_leg(&context(&source)).unwrap();
        // Marked when the handoff is committed, before the move task runs.
        run.begin_open();
        assert!(
            !run.leg_ended(
                source_key,
                failed(TranscriptionFailure::CloseFailed),
                |_| {}
            ),
            "the target is still to open, so the source's failure does not end the run"
        );
        // The move then opens the target and retires the source.
        let target_key = run.admit_leg(&context(&target)).unwrap();
        run.retire_leg(&source);
        assert_eq!(
            run.end_open(),
            None,
            "the target is current, so nothing ends the run"
        );
        run.note_cancel(TranscriptionEndReason::Stopped);
        assert_eq!(
            run.run_end_reason(),
            TranscriptionEndReason::Stopped,
            "the retired source's failure is not the run's reason"
        );
        assert!(
            !run.leg_ended(target_key, TranscriptionEndReason::Stopped, |_| {}),
            "a normal stop ends the run through its stop, not as a failure"
        );
    }

    #[test]
    fn a_pending_move_that_never_happens_ends_a_connection_run_with_the_failure() {
        let run = run(false);
        let source = ConnectionId::new();
        run.announce(|_| {});
        let source_key = run.admit_leg(&context(&source)).unwrap();
        run.begin_open();
        assert!(!run.leg_ended(
            source_key,
            failed(TranscriptionFailure::CloseFailed),
            |_| {}
        ));
        assert_eq!(
            run.end_open(),
            Some(failed(TranscriptionFailure::CloseFailed)),
            "no leg is left and none is opening, so the run ends with its failure"
        );
    }

    #[tokio::test]
    async fn a_leg_that_never_finishes_is_closed_out_at_the_run_end() {
        let run = run(false);
        let stuck = ConnectionId::new();
        let stuck_context = context(&stuck);
        run.announce(|_| {});
        let key = run.admit_leg(&stuck_context).expect("admitted");
        assert!(
            !run.wait_legs_idle(Duration::from_millis(50)).await,
            "the wait for legs is bounded"
        );

        let mut emitted = Vec::new();
        assert!(run.close(|event| emitted.push(event)));
        assert!(
            matches!(
                &emitted[..],
                [
                    Event::TranscriptionLegEnded {
                        connection_id,
                        reason: TranscriptionEndReason::Failed(TranscriptionFailure::TeardownTimedOut),
                        ..
                    },
                    Event::TranscriptionEnded {
                        reason: TranscriptionEndReason::Failed(TranscriptionFailure::TeardownTimedOut),
                        last_seq: 0,
                        ..
                    },
                ] if *connection_id == stuck
            ),
            "the stuck current leg is reported, and its failure ends the Connection run: {} events",
            emitted.len()
        );

        // Whatever the stuck leg does later emits nothing.
        let mut late = Vec::new();
        assert!(
            !run.leg_ended(key, TranscriptionEndReason::Stopped, |event| late
                .push(event)),
            "a leg the run has closed out ends no run"
        );
        let mut segmenter = LegSegmenter::default();
        run.record(
            &mut segmenter,
            &stuck_context,
            AsrSegment::new(AsrResult {
                stream_id: StreamId::new(),
                speaker: None,
                text: "late".into(),
                confidence: 0.5,
                is_final: true,
            }),
            |event| late.push(event),
        );
        assert!(late.is_empty(), "nothing is emitted after the run's end");
        assert!(!run.close(|_| panic!("a closed run emits nothing more")));
    }

    #[test]
    fn the_run_reason_follows_the_leg_that_is_current_when_it_ends() {
        let run = run(false);
        let source = ConnectionId::new();
        run.announce(|_| {});
        let source_key = run.admit_leg(&context(&source)).unwrap();
        run.note_leg_reason(&source, failed(TranscriptionFailure::PushFailed));
        run.retire_leg(&source);
        assert_eq!(
            run.run_end_reason(),
            TranscriptionEndReason::AudioEnded,
            "a failure of a leg that was retired before the run ends is not the reason"
        );
        run.leg_ended(source_key, failed(TranscriptionFailure::PushFailed), |_| {});
        run.note_cancel(TranscriptionEndReason::Stopped);
        assert_eq!(run.run_end_reason(), TranscriptionEndReason::Stopped);
    }
}
