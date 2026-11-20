//! Audio looper engine: drives the params of a `looper_audio*` voice.
//!
//! The synthdef records the voice's `in` input into a persistent ring
//! buffer while armed. The runtime never touches audio; it only sets
//! params, time-tagged so loop points land on the bar:
//!
//! | param      | meaning                                                      |
//! |------------|--------------------------------------------------------------|
//! | `rec`      | 1 = take open. Rising edge latches loop start, falling edge  |
//! |            | latches loop end. `offset` back-dates edges only while fresh |
//! |            | raw-ring pre-roll is available; re-record starts live.       |
//! | `play`     | 1 = loop plays. Rising edge restarts from loop start plus    |
//! |            | `offset` seconds.                                            |
//! | `overdub`  | 1 = input is layered onto the loop at the play head.         |
//! | `clear`    | counter; every change forgets the loop.                      |
//! | `offset`   | seconds the edge that reads it is late relative to the bar.  |
//! | `feedback` | how much of the existing loop survives an overdub pass.      |
//! | `level`    | playback level.                                              |
//! | `head`     | seconds into the loop the play head restarts at on an edge.  |
//! | `threshold`, `silence_threshold` | linear input levels for the synth's   |
//! |            | onset / silence report (`SendTrig` id 100) in auto mode.     |

use super::{LooperAction, LooperClock, LooperPhase};
use crate::reload::LoopLength;
use crate::types::ids::VoiceId;

pub const PARAM_REC: &str = "rec";
pub const PARAM_PLAY: &str = "play";
pub const PARAM_OVERDUB: &str = "overdub";
pub const PARAM_CLEAR: &str = "clear";
pub const PARAM_OFFSET: &str = "offset";
pub const PARAM_FEEDBACK: &str = "feedback";
pub const PARAM_LEVEL: &str = "level";
/// Seconds into the loop the play head restarts at on a `play` / loop-close
/// edge (the runtime keeps it inside the loop length).
pub const PARAM_HEAD: &str = "head";
/// Linear input level above which the synth reports "sound" (auto mode).
pub const PARAM_THRESHOLD: &str = "threshold";
/// Linear input level below which the synth reports "silence" (auto mode).
pub const PARAM_SILENCE_THRESHOLD: &str = "silence_threshold";

/// Decays that end shortly after a bar line still close the loop on that
/// bar instead of adding a whole bar of silence (fraction of a bar).
const TAIL_TOLERANCE_BARS: f64 = 0.125;

/// Hands-free capture settings for an audio looper.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AutoDetect {
    /// Bars of silence that close a take.
    pub silence_bars: f64,
    /// Pre-roll kept before the onset when the length mode is `Free`.
    pub lookback_secs: f64,
}

/// Time-tagged sets are sent at least this far ahead so the bundle is never
/// late at scsynth.
const SCHEDULE_LEAD_SECS: f64 = 0.02;
/// Shortest free-length loop, in beats.
const MIN_FREE_LOOP_BEATS: f64 = 0.25;

/// State of one audio looper.
#[derive(Debug)]
pub struct AudioLoopState {
    pub voice_id: VoiceId,
    max_seconds: f64,
    length: LoopLength,
    feedback: f32,
    /// Bar at which the current or last take started.
    take_start: Option<f64>,
    loop_beats: Option<f64>,
    /// Beat at which a scheduled close lands (phase flips there).
    pending_close_at: Option<f64>,
    close_then_play: bool,
    /// Loop was playing when the transport stopped.
    resume_on_start: bool,
    /// Monotonic counter sent as the `clear` param.
    clear_count: u32,
    /// Hands-free capture (onset starts, silence or fixed bars close).
    auto: Option<AutoDetect>,
    /// Input currently above the onset threshold (auto mode).
    active: bool,
    /// Beat at which the input last fell silent while recording.
    silence_since: Option<f64>,
    /// A fixed-length auto take is waiting for the transport to start.
    deferred_onset: bool,
}

impl AudioLoopState {
    pub fn new(
        voice_id: VoiceId,
        max_seconds: f64,
        length: LoopLength,
        feedback: f32,
        auto: Option<AutoDetect>,
    ) -> Self {
        Self {
            voice_id,
            max_seconds: max_seconds.max(1.0),
            length,
            feedback: feedback.clamp(0.0, 1.0),
            take_start: None,
            loop_beats: None,
            pending_close_at: None,
            close_then_play: true,
            resume_on_start: false,
            clear_count: 0,
            auto,
            active: false,
            silence_since: None,
            deferred_onset: false,
        }
    }

    pub fn is_auto(&self) -> bool {
        self.auto.is_some()
    }

    /// Play-head restart position for an edge that is `offset_secs` late,
    /// folded into the loop so it never lands past the loop end.
    fn head_for(&self, offset_secs: f64, clock: &LooperClock) -> f32 {
        match self.loop_beats {
            Some(beats) if beats > 0.0 => {
                let loop_secs = clock.beats_to_secs(beats);
                (offset_secs % loop_secs) as f32
            }
            _ => offset_secs as f32,
        }
    }

    pub fn has_loop(&self) -> bool {
        self.loop_beats.is_some()
    }

    pub fn loop_beats(&self) -> Option<f64> {
        self.loop_beats
    }

    pub fn take_start(&self) -> Option<f64> {
        self.take_start
    }

    pub fn pending_close_at(&self) -> Option<f64> {
        self.pending_close_at
    }

    fn set(&self, param: &str, value: f32, at_beat: Option<f64>) -> LooperAction {
        LooperAction::SetVoiceParam {
            voice_id: self.voice_id,
            param: param.to_string(),
            value,
            at_beat,
        }
    }

    /// Pick the beat a param set lands on and how late it is relative to
    /// `target`. Late presses are back-dated through `offset`; early presses
    /// wait for the bar.
    fn schedule(&self, clock: &LooperClock, target: f64) -> (Option<f64>, f64) {
        if !clock.playing {
            return (None, 0.0);
        }
        let lead = clock.secs_to_beats(SCHEDULE_LEAD_SECS);
        let at = if target >= clock.beat + lead {
            target
        } else {
            clock.beat + lead
        };
        (Some(at), clock.beats_to_secs(at - target).max(0.0))
    }

    /// Bars that fit into the ring buffer at this tempo.
    fn max_bars(&self, clock: &LooperClock) -> f64 {
        (self.max_seconds / clock.beats_to_secs(clock.beats_per_bar))
            .floor()
            .max(1.0)
    }

    /// Start a new take, discarding any existing loop. The raw ring stops
    /// receiving fresh input while a loop exists, so a replacement take
    /// cannot safely use pre-roll and starts at the scheduled `rec` edge.
    pub fn record(
        &mut self,
        _phase: LooperPhase,
        clock: &LooperClock,
    ) -> (Vec<LooperAction>, LooperPhase) {
        let target = match self.length {
            LoopLength::Free => clock.beat,
            _ if clock.playing => clock.bar_round(clock.beat),
            _ => clock.beat,
        };
        self.record_at(target, clock)
    }

    /// Open a take whose start is `target` (a bar line, or a back-dated
    /// onset in free mode).
    fn record_at(&mut self, target: f64, clock: &LooperClock) -> (Vec<LooperAction>, LooperPhase) {
        let replacing_loop = self.has_loop();
        self.silence_since = None;
        let (at, scheduled_offset) = self.schedule(clock, target);
        let (start, offset) = if replacing_loop {
            (at.unwrap_or(target), 0.0)
        } else {
            (target, scheduled_offset)
        };
        let mut actions = vec![
            self.set(PARAM_PLAY, 0.0, at),
            self.set(PARAM_OVERDUB, 0.0, at),
            self.set(PARAM_OFFSET, offset as f32, at),
            self.set(PARAM_REC, 1.0, at),
        ];
        self.take_start = Some(start);
        self.loop_beats = None;
        self.pending_close_at = None;
        self.close_then_play = true;
        self.resume_on_start = false;

        actions.extend(self.schedule_fixed_close(start, clock));
        (actions, LooperPhase::Recording)
    }

    /// Schedule the close of a fixed-length (`Bars(n)`) take that started at
    /// `start`. Needs a running transport: bar math is meaningless while it
    /// is stopped, so such a take is scheduled by [`Self::tick`] once the
    /// transport runs.
    fn schedule_fixed_close(&mut self, start: f64, clock: &LooperClock) -> Vec<LooperAction> {
        let (LoopLength::Bars(n), true) = (self.length, clock.playing) else {
            return Vec::new();
        };
        let mut bars = n.max(1) as f64;
        let max_bars = self.max_bars(clock);
        if bars > max_bars {
            tracing::warn!(
                "Audio looper voice {:?}: {} bars exceed the {}s buffer; recording {} bars",
                self.voice_id,
                bars,
                self.max_seconds,
                max_bars
            );
            bars = max_bars;
        }
        let close = start + bars * clock.beats_per_bar;
        self.pending_close_at = Some(close);
        vec![
            self.set(PARAM_OFFSET, 0.0, Some(close)),
            self.set(PARAM_REC, 0.0, Some(close)),
            self.set(PARAM_PLAY, 1.0, Some(close)),
        ]
    }

    fn close_target(&self, clock: &LooperClock) -> f64 {
        let start = self.take_start.unwrap_or(clock.beat);
        if !clock.playing {
            return clock.beat.max(start + MIN_FREE_LOOP_BEATS);
        }
        let raw = match self.length {
            LoopLength::BarQuantized => {
                clock.bar_round(clock.beat).max(start + clock.beats_per_bar)
            }
            LoopLength::Bars(n) => start + n.max(1) as f64 * clock.beats_per_bar,
            LoopLength::Free => clock.beat.max(start + MIN_FREE_LOOP_BEATS),
        };
        let max_beats = clock.secs_to_beats(self.max_seconds);
        if raw - start > max_beats + 1e-9 {
            let clamped = match self.length {
                LoopLength::Free => start + max_beats,
                _ => start + self.max_bars(clock) * clock.beats_per_bar,
            };
            tracing::warn!(
                "Audio looper voice {:?}: take longer than the {}s buffer; closing at {:.2} beats",
                self.voice_id,
                self.max_seconds,
                clamped - start
            );
            return clamped;
        }
        raw
    }

    pub fn close_loop(&mut self, clock: &LooperClock) -> (Vec<LooperAction>, LooperPhase) {
        self.close_with(true, clock)
    }

    fn close_with(&mut self, play: bool, clock: &LooperClock) -> (Vec<LooperAction>, LooperPhase) {
        // Fixed-length takes already have their close scheduled; a press
        // only decides whether playback follows it.
        if let (LoopLength::Bars(_), Some(close)) = (self.length, self.pending_close_at) {
            self.close_then_play = play;
            if play {
                return (Vec::new(), LooperPhase::Recording);
            }
            return (
                vec![self.set(PARAM_PLAY, 0.0, Some(close))],
                LooperPhase::Recording,
            );
        }

        let target = self.close_target(clock);
        self.close_at(target, play, clock)
    }

    /// Close the take at `target` (past targets are back-dated through
    /// `offset`; the play head lands where it would have been had playback
    /// started exactly at the close).
    fn close_at(
        &mut self,
        target: f64,
        play: bool,
        clock: &LooperClock,
    ) -> (Vec<LooperAction>, LooperPhase) {
        let start = self.take_start.unwrap_or(target);
        let (at, offset) = self.schedule(clock, target);
        let scheduled = target > clock.beat + 1e-6;
        if !scheduled {
            self.loop_beats = Some((target - start).max(MIN_FREE_LOOP_BEATS));
        }
        let head = self.head_for(offset, clock);
        let actions = vec![
            self.set(PARAM_OFFSET, offset as f32, at),
            self.set(PARAM_HEAD, head, at),
            self.set(PARAM_REC, 0.0, at),
            self.set(PARAM_PLAY, if play { 1.0 } else { 0.0 }, at),
        ];
        self.silence_since = None;
        if scheduled {
            self.pending_close_at = Some(target);
            self.close_then_play = play;
            return (actions, LooperPhase::Recording);
        }
        self.pending_close_at = None;
        (
            actions,
            if play {
                LooperPhase::Playing
            } else {
                LooperPhase::Stopped
            },
        )
    }

    /// Resume a stopped loop from its start, on the bar.
    pub fn play(&mut self, clock: &LooperClock) -> (Vec<LooperAction>, LooperPhase) {
        if !self.has_loop() {
            return (Vec::new(), LooperPhase::Idle);
        }
        let target = match self.length {
            LoopLength::Free => clock.beat,
            _ if clock.playing => clock.bar_round(clock.beat),
            _ => clock.beat,
        };
        let (at, offset) = self.schedule(clock, target);
        self.resume_on_start = false;
        (
            vec![
                self.set(PARAM_OFFSET, offset as f32, at),
                self.set(PARAM_HEAD, self.head_for(offset, clock), at),
                self.set(PARAM_PLAY, 1.0, at),
            ],
            LooperPhase::Playing,
        )
    }

    pub fn stop(
        &mut self,
        phase: LooperPhase,
        clock: &LooperClock,
    ) -> (Vec<LooperAction>, LooperPhase) {
        match phase {
            LooperPhase::Recording => self.close_with(false, clock),
            LooperPhase::Playing | LooperPhase::Overdubbing => {
                self.resume_on_start = false;
                (
                    vec![
                        self.set(PARAM_OVERDUB, 0.0, None),
                        self.set(PARAM_PLAY, 0.0, None),
                    ],
                    LooperPhase::Stopped,
                )
            }
            other => (Vec::new(), other),
        }
    }

    pub fn overdub(&mut self, _clock: &LooperClock) -> (Vec<LooperAction>, LooperPhase) {
        (
            vec![self.set(PARAM_OVERDUB, 1.0, None)],
            LooperPhase::Overdubbing,
        )
    }

    pub fn end_overdub(
        &mut self,
        discard: bool,
        _clock: &LooperClock,
    ) -> (Vec<LooperAction>, LooperPhase) {
        if discard {
            tracing::debug!(
                "Audio looper voice {:?}: overdub undo is not supported; keeping the layered audio",
                self.voice_id
            );
        }
        (
            vec![self.set(PARAM_OVERDUB, 0.0, None)],
            LooperPhase::Playing,
        )
    }

    fn clear_actions(&mut self) -> Vec<LooperAction> {
        self.clear_count = self.clear_count.wrapping_add(1);
        vec![
            self.set(PARAM_OVERDUB, 0.0, None),
            self.set(PARAM_PLAY, 0.0, None),
            self.set(PARAM_REC, 0.0, None),
            self.set(PARAM_CLEAR, self.clear_count as f32, None),
        ]
    }

    pub fn clear(&mut self, _phase: LooperPhase, _clock: &LooperClock) -> Vec<LooperAction> {
        self.take_start = None;
        self.loop_beats = None;
        self.pending_close_at = None;
        self.resume_on_start = false;
        self.silence_since = None;
        self.clear_actions()
    }

    // -------------------------------------------------------------------
    // Auto mode: onset starts, silence (or fixed bars) closes
    // -------------------------------------------------------------------

    /// Input crossed the onset threshold (`active`) or fell below the
    /// silence threshold. Only an idle auto looper starts a take; while a
    /// loop plays the performer is expected to play along, so onsets are
    /// ignored until the loop is cleared.
    pub fn on_activity(
        &mut self,
        active: bool,
        phase: LooperPhase,
        clock: &LooperClock,
    ) -> (Vec<LooperAction>, LooperPhase) {
        self.active = active;
        let Some(auto) = self.auto else {
            return (Vec::new(), phase);
        };
        if !active {
            self.deferred_onset = false;
        }
        match (active, phase) {
            // A fixed-length take is counted in bars, which only exist while
            // the transport runs. Recording now would leave a take that no
            // bar count ever closes, so wait for the transport (see `tick`).
            (true, LooperPhase::Idle)
                if !clock.playing && matches!(self.length, LoopLength::Bars(_)) =>
            {
                self.deferred_onset = true;
                (Vec::new(), phase)
            }
            (true, LooperPhase::Idle) => {
                let target = match self.length {
                    LoopLength::Free => clock.beat - clock.secs_to_beats(auto.lookback_secs),
                    _ if clock.playing => clock.bar_round(clock.beat),
                    _ => clock.beat,
                };
                self.record_at(target, clock)
            }
            (true, _) => {
                self.silence_since = None;
                (Vec::new(), phase)
            }
            (false, LooperPhase::Recording) => {
                self.silence_since = Some(clock.beat);
                (Vec::new(), phase)
            }
            (false, _) => (Vec::new(), phase),
        }
    }

    /// Where a take ends when the input went quiet at `silence_start`:
    /// the bar line the sound ended on (decays that spill a little past a
    /// bar line count as ending on it), never shorter than one bar.
    fn silence_close_target(&self, silence_start: f64, clock: &LooperClock) -> f64 {
        let start = self.take_start.unwrap_or(silence_start);
        let tail = match self.auto {
            Some(auto) => clock.secs_to_beats(auto.lookback_secs),
            None => 0.0,
        };
        let raw = match self.length {
            LoopLength::Free => (silence_start + tail).max(start + MIN_FREE_LOOP_BEATS),
            _ => {
                let bpb = clock.beats_per_bar;
                let tolerance = TAIL_TOLERANCE_BARS * bpb;
                let end = ((silence_start - tolerance) / bpb).ceil() * bpb;
                end.max(start + bpb)
            }
        };
        let max_beats = clock.secs_to_beats(self.max_seconds);
        if raw - start > max_beats + 1e-9 {
            return match self.length {
                LoopLength::Free => start + max_beats,
                _ => start + self.max_bars(clock) * clock.beats_per_bar,
            };
        }
        raw
    }

    pub fn undo(
        &mut self,
        phase: LooperPhase,
        _clock: &LooperClock,
    ) -> (Vec<LooperAction>, LooperPhase) {
        tracing::debug!(
            "Audio looper voice {:?}: undo is not supported for audio loops",
            self.voice_id
        );
        (Vec::new(), phase)
    }

    pub fn set_feedback(&mut self, value: f32) -> Vec<LooperAction> {
        self.feedback = value.clamp(0.0, 1.0);
        vec![self.set(PARAM_FEEDBACK, self.feedback, None)]
    }

    pub fn set_level(&mut self, value: f32) -> Vec<LooperAction> {
        vec![self.set(PARAM_LEVEL, value.clamp(0.0, 1.0), None)]
    }

    pub fn tick(
        &mut self,
        phase: LooperPhase,
        clock: &LooperClock,
    ) -> (Vec<LooperAction>, LooperPhase) {
        // Sound was already present while the transport was stopped: start
        // the fixed-length take on the bar line now that bars exist.
        if phase == LooperPhase::Idle && self.deferred_onset && clock.playing {
            self.deferred_onset = false;
            if self.active {
                return self.record_at(clock.bar_round(clock.beat), clock);
            }
        }
        if phase == LooperPhase::Recording {
            if let Some(close) = self.pending_close_at {
                if clock.beat + 1e-9 >= close {
                    self.pending_close_at = None;
                    let start = self.take_start.unwrap_or(close);
                    self.loop_beats = Some((close - start).max(MIN_FREE_LOOP_BEATS));
                    let next = if self.close_then_play {
                        LooperPhase::Playing
                    } else {
                        LooperPhase::Stopped
                    };
                    return (Vec::new(), next);
                }
            }
            // Hands-free close: the input has been quiet for `silence_bars`.
            if let (Some(auto), Some(silence_start), None) =
                (self.auto, self.silence_since, self.pending_close_at)
            {
                let window = auto.silence_bars.max(0.0) * clock.beats_per_bar;
                if clock.beat - silence_start >= window {
                    let target = self.silence_close_target(silence_start, clock);
                    return self.close_at(target, true, clock);
                }
            }
        }
        (Vec::new(), phase)
    }

    /// Transport stop pauses playback and discards an open take.
    pub fn transport_stopped(&mut self, phase: LooperPhase) -> (Vec<LooperAction>, LooperPhase) {
        match phase {
            LooperPhase::Recording => {
                self.take_start = None;
                self.loop_beats = None;
                self.pending_close_at = None;
                self.silence_since = None;
                (self.clear_actions(), LooperPhase::Idle)
            }
            LooperPhase::Playing | LooperPhase::Overdubbing => {
                self.resume_on_start = true;
                (
                    vec![
                        self.set(PARAM_OVERDUB, 0.0, None),
                        self.set(PARAM_PLAY, 0.0, None),
                    ],
                    LooperPhase::Stopped,
                )
            }
            other => (Vec::new(), other),
        }
    }

    /// Transport start resumes a loop that was playing when it stopped.
    pub fn transport_started(
        &mut self,
        phase: LooperPhase,
        clock: &LooperClock,
    ) -> (Vec<LooperAction>, LooperPhase) {
        if phase == LooperPhase::Stopped && self.resume_on_start && self.has_loop() {
            return self.play(clock);
        }
        (Vec::new(), phase)
    }

    /// Config removed: silence the voice and forget the loop.
    pub fn teardown(&mut self, _phase: LooperPhase) -> Vec<LooperAction> {
        self.take_start = None;
        self.loop_beats = None;
        self.pending_close_at = None;
        self.silence_since = None;
        self.clear_actions()
    }
}
