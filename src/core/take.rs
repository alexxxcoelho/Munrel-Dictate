// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! The dictation state machine, with no microphone, thread or window in it.
//!
//! ```text
//!   Idle ──start──▶ Starting ──engine recording──▶ Recording ──stop──▶ Transcribing
//!    ▲                 │  (stop while opening:          │                  │
//!    │                 │   stop as soon as it opens)    └──final text──────┤
//!    │                 └──────────final text────────────────────────────────▼
//!    └──────────finished / cancel / failure / empty take──────────── Delivering
//! ```
//!
//! Every take has a number. Engine events carry the number of the take they
//! belong to, and an event for any other number is ignored: a late event of a
//! cancelled take can never touch the next one. The machine never performs
//! anything itself: each input returns the [`Effect`]s the caller must carry
//! out, in order, outside any lock.

/// What the window shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Phase {
    Idle,
    /// Microphone opening / model loading.
    Starting,
    Listening,
    Paused,
    Transcribing,
    Error(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Idle,
    /// The microphone is opening or the model loading. `opened`: the live
    /// session exists. `stop_pending`: the user already asked to stop before
    /// it existed; it is stopped the moment it does.
    Starting {
        take: u64,
        opened: bool,
        stop_pending: bool,
    },
    Recording {
        take: u64,
        paused: bool,
    },
    /// Recording is over, the recogniser finishes.
    Transcribing {
        take: u64,
    },
    /// The final text is being enhanced, delivered and recorded.
    Delivering {
        take: u64,
    },
}

impl State {
    pub fn take(&self) -> Option<u64> {
        match *self {
            State::Idle => None,
            State::Starting { take, .. }
            | State::Recording { take, .. }
            | State::Transcribing { take }
            | State::Delivering { take } => Some(take),
        }
    }
}

/// What happened, from the user or from the engine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Input {
    /// The user asked for a take (button, shortcut, menu).
    Start,
    /// The user asked to stop listening (second press, key released).
    Stop,
    /// The user discarded the take (Escape, Annuler, menu, quit).
    Cancel,
    /// The worker opened the live session of `take`.
    SessionOpened(u64),
    /// The worker could not open it (no model, no microphone).
    OpenFailed(u64, String),
    /// Engine states of `take`.
    EngineLoading(u64),
    EngineRecording(u64),
    EnginePaused(u64),
    EngineTranscribing(u64),
    /// The recogniser produced the final text of `take`.
    Final(u64),
    /// The engine is done with `take` (after `Final`, or with nothing).
    EngineDone(u64),
    EngineCanceled(u64),
    EngineFailed(u64),
    /// The delivery pipeline of `take` has finished.
    Delivered(u64),
}

/// What the caller must do, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    /// Show this phase.
    Show(Phase),
    /// Play the start cue, then silence the other apps (if enabled).
    BeginTake,
    /// Put the other apps' sound back, play the stop cue.
    StopCue,
    /// Restore the other apps' sound (idempotent; every way out of a take
    /// passes here, so a cancelled or failed take restores too).
    RestoreSound,
    /// Open the live session of this take on a worker.
    Open(u64),
    StopSession(u64),
    CancelSession(u64),
    /// Release the session's threads (worker).
    Join(u64),
    /// Run the delivery pipeline on the final text of this take.
    Finish(u64),
    /// Tell the user why the take ended.
    Warn(String),
}

#[derive(Debug, Clone)]
pub struct Machine {
    state: State,
    last_take: u64,
}

impl Default for Machine {
    fn default() -> Self {
        Self::new()
    }
}

/// Shown when the engine reports a failure without words.
pub const INTERRUPTED: &str = "La prise s'est interrompue.";

impl Machine {
    pub const fn new() -> Self {
        Machine {
            state: State::Idle,
            last_take: 0,
        }
    }

    pub fn state(&self) -> State {
        self.state
    }

    /// A take is starting, listening, transcribing or delivering.
    pub fn busy(&self) -> bool {
        self.state != State::Idle
    }

    /// The number of the take in flight, or of the last one.
    pub fn last_take(&self) -> u64 {
        self.last_take
    }

    fn is_current(&self, take: u64) -> bool {
        self.state.take() == Some(take)
    }

    fn to_idle(&mut self, take: u64, mut effects: Vec<Effect>) -> Vec<Effect> {
        self.state = State::Idle;
        effects.push(Effect::RestoreSound);
        effects.push(Effect::Show(Phase::Idle));
        effects.push(Effect::Join(take));
        effects
    }

    fn fail(&mut self, take: u64, message: String) -> Vec<Effect> {
        self.state = State::Idle;
        vec![
            Effect::RestoreSound,
            Effect::Warn(message.clone()),
            Effect::Show(Phase::Error(message)),
            Effect::Join(take),
        ]
    }

    pub fn handle(&mut self, input: Input) -> Vec<Effect> {
        use Input::*;
        match (self.state, input) {
            (State::Idle, Start) => {
                self.last_take += 1;
                let take = self.last_take;
                self.state = State::Starting {
                    take,
                    opened: false,
                    stop_pending: false,
                };
                vec![
                    Effect::Show(Phase::Starting),
                    Effect::BeginTake,
                    Effect::Open(take),
                ]
            }
            // A second start while busy changes nothing (the toggle shortcut
            // maps a second press to Stop before it gets here).
            (_, Start) => Vec::new(),

            (
                State::Starting {
                    take, opened: true, ..
                },
                Stop,
            ) => {
                self.state = State::Transcribing { take };
                vec![
                    Effect::StopCue,
                    Effect::Show(Phase::Transcribing),
                    Effect::StopSession(take),
                ]
            }
            (
                State::Starting {
                    take,
                    opened: false,
                    ..
                },
                Stop,
            ) => {
                self.state = State::Starting {
                    take,
                    opened: false,
                    stop_pending: true,
                };
                vec![Effect::StopCue, Effect::Show(Phase::Transcribing)]
            }
            (State::Recording { take, .. }, Stop) => {
                self.state = State::Transcribing { take };
                vec![
                    Effect::StopCue,
                    Effect::Show(Phase::Transcribing),
                    Effect::StopSession(take),
                ]
            }
            (_, Stop) => Vec::new(),

            // Delivery has started: the text is already on its way.
            (State::Delivering { .. }, Cancel) | (State::Idle, Cancel) => Vec::new(),
            (state, Cancel) => {
                let take = state.take().unwrap_or(self.last_take);
                self.to_idle(take, vec![Effect::CancelSession(take)])
            }

            (state, SessionOpened(take)) => match state {
                State::Starting {
                    take: current,
                    stop_pending: true,
                    ..
                } if current == take => {
                    self.state = State::Transcribing { take };
                    vec![Effect::StopSession(take)]
                }
                State::Starting {
                    take: current,
                    stop_pending: false,
                    ..
                } if current == take => {
                    self.state = State::Starting {
                        take,
                        opened: true,
                        stop_pending: false,
                    };
                    Vec::new()
                }
                _ if self.is_current(take) => Vec::new(),
                // The take was cancelled while the microphone opened: close
                // what just opened instead of letting it record.
                _ => vec![Effect::CancelSession(take), Effect::Join(take)],
            },
            (_, OpenFailed(take, message)) if self.is_current(take) => self.fail(take, message),
            (_, OpenFailed(..)) => Vec::new(),

            (
                State::Starting {
                    take,
                    stop_pending: false,
                    ..
                },
                EngineLoading(t),
            ) if t == take => {
                vec![Effect::Show(Phase::Starting)]
            }
            (
                State::Starting {
                    take,
                    stop_pending: false,
                    ..
                },
                EngineRecording(t),
            ) if t == take => {
                self.state = State::Recording {
                    take,
                    paused: false,
                };
                vec![Effect::Show(Phase::Listening)]
            }
            (State::Recording { take, paused: true }, EngineRecording(t)) if t == take => {
                self.state = State::Recording {
                    take,
                    paused: false,
                };
                vec![Effect::Show(Phase::Listening)]
            }
            (State::Recording { take, .. }, EnginePaused(t)) if t == take => {
                self.state = State::Recording { take, paused: true };
                vec![Effect::Show(Phase::Paused)]
            }
            (State::Recording { take, .. }, EngineTranscribing(t)) if t == take => {
                self.state = State::Transcribing { take };
                vec![Effect::Show(Phase::Transcribing)]
            }

            (state, Final(take))
                if self.is_current(take) && !matches!(state, State::Delivering { .. }) =>
            {
                self.state = State::Delivering { take };
                vec![
                    Effect::RestoreSound,
                    Effect::Show(Phase::Transcribing),
                    Effect::Finish(take),
                ]
            }
            // Done after Final: the pipeline ends the take.
            (State::Delivering { .. }, EngineDone(_)) => Vec::new(),
            // Done with no Final: nothing was recognised.
            (_, EngineDone(take)) if self.is_current(take) => self.to_idle(take, Vec::new()),
            (_, EngineCanceled(take)) if self.is_current(take) => self.to_idle(take, Vec::new()),
            (State::Delivering { .. }, EngineFailed(_)) => Vec::new(),
            (_, EngineFailed(take)) if self.is_current(take) => self.fail(take, INTERRUPTED.into()),
            (State::Delivering { take }, Delivered(t)) if t == take => {
                self.to_idle(take, Vec::new())
            }

            // Anything else is a late or foreign event: ignored.
            _ => Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Effect::*;
    use Input::*;

    fn started() -> Machine {
        let mut machine = Machine::new();
        machine.handle(Start);
        machine
    }

    fn recording() -> Machine {
        let mut machine = started();
        machine.handle(SessionOpened(1));
        machine.handle(EngineRecording(1));
        machine
    }

    #[test]
    fn a_normal_take_goes_round_the_loop() {
        let mut m = Machine::new();
        assert!(!m.busy());
        assert_eq!(
            m.handle(Start),
            vec![Show(Phase::Starting), BeginTake, Open(1)]
        );
        assert!(m.busy());
        assert_eq!(m.handle(SessionOpened(1)), vec![]);
        assert_eq!(m.handle(EngineLoading(1)), vec![Show(Phase::Starting)]);
        assert_eq!(m.handle(EngineRecording(1)), vec![Show(Phase::Listening)]);
        assert_eq!(
            m.state(),
            State::Recording {
                take: 1,
                paused: false
            }
        );
        assert_eq!(
            m.handle(Stop),
            vec![StopCue, Show(Phase::Transcribing), StopSession(1)]
        );
        assert_eq!(
            m.handle(EngineTranscribing(1)),
            vec![],
            "already transcribing"
        );
        assert_eq!(
            m.handle(Final(1)),
            vec![RestoreSound, Show(Phase::Transcribing), Finish(1)]
        );
        assert_eq!(
            m.handle(EngineDone(1)),
            vec![],
            "the pipeline ends the take"
        );
        assert_eq!(
            m.handle(Delivered(1)),
            vec![RestoreSound, Show(Phase::Idle), Join(1)]
        );
        assert_eq!(m.state(), State::Idle);
        assert_eq!(m.last_take(), 1);
    }

    #[test]
    fn takes_are_numbered() {
        let mut m = Machine::new();
        m.handle(Start);
        m.handle(Cancel);
        assert_eq!(
            m.handle(Start),
            vec![Show(Phase::Starting), BeginTake, Open(2)]
        );
        assert_eq!(m.last_take(), 2);
    }

    #[test]
    fn a_second_start_while_busy_does_nothing() {
        for mut m in [started(), recording()] {
            let before = m.state();
            assert_eq!(m.handle(Start), vec![]);
            assert_eq!(m.state(), before);
        }
    }

    #[test]
    fn stop_while_the_microphone_opens_stops_as_soon_as_it_opens() {
        let mut m = started();
        assert_eq!(m.handle(Stop), vec![StopCue, Show(Phase::Transcribing)]);
        // A recording event of the opening session must not flip back.
        assert_eq!(m.handle(EngineRecording(1)), vec![]);
        assert_eq!(m.handle(SessionOpened(1)), vec![StopSession(1)]);
        assert_eq!(m.state(), State::Transcribing { take: 1 });
        assert_eq!(
            m.handle(Final(1)),
            vec![RestoreSound, Show(Phase::Transcribing), Finish(1)]
        );
    }

    #[test]
    fn stop_after_the_session_opened_stops_it_at_once() {
        let mut m = started();
        m.handle(SessionOpened(1));
        m.handle(EngineLoading(1));
        // The session exists: it is stopped right away.
        assert_eq!(
            m.handle(Stop),
            vec![StopCue, Show(Phase::Transcribing), StopSession(1)]
        );
        assert_eq!(m.state(), State::Transcribing { take: 1 });
        assert_eq!(
            m.handle(EngineRecording(1)),
            vec![],
            "no flip back to listening"
        );
        assert!(m.busy());
    }

    #[test]
    fn stop_when_idle_or_transcribing_does_nothing() {
        let mut m = Machine::new();
        assert_eq!(m.handle(Stop), vec![]);
        let mut m = recording();
        m.handle(Stop);
        assert_eq!(m.handle(Stop), vec![]);
    }

    #[test]
    fn cancel_from_every_busy_state_restores_and_releases() {
        let expected = vec![CancelSession(1), RestoreSound, Show(Phase::Idle), Join(1)];
        let mut m = started();
        assert_eq!(m.handle(Cancel), expected);
        let mut m = recording();
        assert_eq!(m.handle(Cancel), expected);
        let mut m = recording();
        m.handle(Stop);
        assert_eq!(m.handle(Cancel), expected);
        assert!(!m.busy());
    }

    #[test]
    fn cancel_during_delivery_is_too_late() {
        let mut m = recording();
        m.handle(Final(1));
        assert_eq!(m.handle(Cancel), vec![]);
        assert_eq!(m.state(), State::Delivering { take: 1 });
        assert_eq!(Machine::new().handle(Cancel), vec![]);
    }

    #[test]
    fn a_session_that_opens_after_a_cancel_is_closed() {
        let mut m = started();
        m.handle(Cancel);
        assert_eq!(m.handle(SessionOpened(1)), vec![CancelSession(1), Join(1)]);
        // Even when a new take has started meanwhile.
        m.handle(Start);
        assert_eq!(m.handle(SessionOpened(1)), vec![CancelSession(1), Join(1)]);
        assert_eq!(m.handle(SessionOpened(2)), vec![]);
    }

    #[test]
    fn late_events_of_an_old_take_are_ignored() {
        let mut m = recording();
        m.handle(Cancel);
        m.handle(Start); // take 2
        for input in [
            EngineRecording(1),
            EngineTranscribing(1),
            Final(1),
            EngineDone(1),
            EngineFailed(1),
            EngineCanceled(1),
            Delivered(1),
            OpenFailed(1, "x".into()),
        ] {
            assert_eq!(m.handle(input.clone()), vec![], "{input:?}");
        }
        assert_eq!(
            m.state(),
            State::Starting {
                take: 2,
                opened: false,
                stop_pending: false
            }
        );
    }

    #[test]
    fn pause_and_resume() {
        let mut m = recording();
        assert_eq!(m.handle(EnginePaused(1)), vec![Show(Phase::Paused)]);
        assert_eq!(
            m.state(),
            State::Recording {
                take: 1,
                paused: true
            }
        );
        assert_eq!(m.handle(EngineRecording(1)), vec![Show(Phase::Listening)]);
        // Stop while paused still stops.
        m.handle(EnginePaused(1));
        assert_eq!(
            m.handle(Stop),
            vec![StopCue, Show(Phase::Transcribing), StopSession(1)]
        );
    }

    #[test]
    fn an_empty_take_ends_without_delivery() {
        let mut m = recording();
        m.handle(Stop);
        assert_eq!(
            m.handle(EngineDone(1)),
            vec![RestoreSound, Show(Phase::Idle), Join(1)]
        );
        assert!(!m.busy());
    }

    #[test]
    fn failures_are_reported_and_restore_the_sound() {
        let mut m = started();
        assert_eq!(
            m.handle(OpenFailed(1, "Microphone indisponible".into())),
            vec![
                RestoreSound,
                Warn("Microphone indisponible".into()),
                Show(Phase::Error("Microphone indisponible".into())),
                Join(1)
            ]
        );
        let mut m = recording();
        let effects = m.handle(EngineFailed(1));
        assert!(effects.contains(&RestoreSound));
        assert!(effects.contains(&Show(Phase::Error(INTERRUPTED.into()))));
        assert!(!m.busy());
    }

    #[test]
    fn a_failure_during_delivery_does_not_cut_the_delivery() {
        let mut m = recording();
        m.handle(Final(1));
        assert_eq!(m.handle(EngineFailed(1)), vec![]);
        assert_eq!(
            m.handle(Delivered(1)),
            vec![RestoreSound, Show(Phase::Idle), Join(1)]
        );
    }

    #[test]
    fn the_engine_canceling_by_itself_returns_to_idle() {
        let mut m = recording();
        assert_eq!(
            m.handle(EngineCanceled(1)),
            vec![RestoreSound, Show(Phase::Idle), Join(1)]
        );
    }

    #[test]
    fn a_final_text_while_still_starting_is_delivered() {
        // Very short take: the engine finalises before reporting Recording.
        let mut m = started();
        m.handle(SessionOpened(1));
        assert_eq!(
            m.handle(Final(1)),
            vec![RestoreSound, Show(Phase::Transcribing), Finish(1)]
        );
    }

    #[test]
    fn every_way_back_to_idle_restores_the_sound() {
        let scenarios: Vec<Vec<Input>> = vec![
            vec![Cancel],
            vec![OpenFailed(1, "e".into())],
            vec![SessionOpened(1), EngineRecording(1), EngineFailed(1)],
            vec![SessionOpened(1), EngineRecording(1), EngineCanceled(1)],
            vec![SessionOpened(1), EngineRecording(1), Stop, EngineDone(1)],
            vec![
                SessionOpened(1),
                EngineRecording(1),
                Stop,
                Final(1),
                Delivered(1),
            ],
        ];
        for scenario in scenarios {
            let mut m = Machine::new();
            m.handle(Start);
            let mut restored = false;
            for input in scenario.clone() {
                restored |= m.handle(input).contains(&RestoreSound);
            }
            assert!(!m.busy(), "{scenario:?}");
            assert!(restored, "{scenario:?}");
        }
    }
}
