//! The supervisor's table: for each state and each event, the next state and the actions the
//! supervisor's runner carries out.

use std::sync::Arc;
use std::time::Duration;

use super::{CodexServiceAvailability, FailedStart, Supervision};
use crate::service::home::CodexServiceKind;
use crate::service::supervisor::events::CodexServiceRecoveryCause;
use crate::service::supervisor::reconnect::RECONNECT_STABLE_UPTIME;
use crate::service::supervisor::start::lasting_launch::ExitBeforeAnswer;
use crate::service::supervisor::transition::action::{LastingServiceEnd, SupervisorAction};
use crate::service::supervisor::transition::event::SupervisorEvent;
use crate::service::supervisor::transition::state::{StoppingThen, SupervisorState};
use crate::session::errors::CodexError;

impl Supervision {
    /// The next state after `event` in `state`, and the actions the runner carries out whole
    /// before it reads the next event.
    #[expect(
        clippy::too_many_lines,
        reason = "one match over every state and event is the table, read whole"
    )]
    pub(super) fn step(
        &mut self,
        state: SupervisorState,
        event: SupervisorEvent,
    ) -> (SupervisorState, Vec<SupervisorAction>) {
        use SupervisorAction as Action;
        use SupervisorEvent as Event;
        use SupervisorState as State;

        match (state, event) {
            // A stale outcome that carries a connection or a process is torn down in every state
            // whose tickets do not name it.
            (
                state,
                Event::Started { launch: ticket, .. }
                | Event::StartFailed { launch: ticket, .. }
                | Event::Reconnected { dial: ticket, .. },
            ) if !state_names_outcome(&state, ticket) => {
                let end = match &state {
                    State::Stopping { end, .. } => *end,
                    State::Stopped
                    | State::Starting { .. }
                    | State::Up { .. }
                    | State::Reconnecting { .. }
                    | State::Restarting { .. }
                    | State::CrashLoop
                    | State::ShutDown => self.lasting_end(None),
                };
                (state, vec![Action::TearDown { ticket, end }])
            }

            // A crash restart still waiting is called off: the second takes its conversations.
            (State::Restarting { .. }, Event::Replaced) => {
                self.is_replaced = true;
                (
                    State::Stopped,
                    vec![
                        Action::CancelPending,
                        Action::RetireRecord,
                        Action::Publish(CodexServiceAvailability::Stopped),
                    ],
                )
            }
            // A crash restart under way is called off and what it launched drains, so it never
            // comes up on the home the second holds.
            (State::Starting { launch, .. }, Event::Replaced) => {
                self.is_replaced = true;
                (
                    State::Stopping {
                        launch,
                        then: StoppingThen::Stopped,
                        end: LastingServiceEnd::Drain,
                    },
                    vec![
                        Action::CancelPending,
                        Action::Publish(CodexServiceAvailability::Stopping),
                    ],
                )
            }
            // A service down after a crash loop waits for no restart: its record goes.
            (State::CrashLoop, Event::Replaced) => {
                self.is_replaced = true;
                (
                    State::Stopped,
                    vec![
                        Action::RetireRecord,
                        Action::Publish(CodexServiceAvailability::Stopped),
                    ],
                )
            }
            (state, Event::Replaced) => {
                self.is_replaced = true;
                (state, Vec::new())
            }
            // A replaced service is never started again: its home's socket is the second's now.
            (State::Stopped, Event::Start | Event::Restart) if self.is_replaced => (
                State::Stopped,
                vec![Action::Publish(CodexServiceAvailability::Stopped)],
            ),
            (State::Stopped, Event::Start) => self.start(None, Vec::new()),
            (State::Stopped, Event::Restart) => {
                self.forget_crashes();
                self.start(None, Vec::new())
            }
            (State::Stopped | State::CrashLoop, Event::Stop) => (
                State::Stopped,
                vec![Action::Publish(CodexServiceAvailability::Stopped)],
            ),
            (
                State::Stopped | State::Restarting { .. } | State::CrashLoop,
                Event::Shutdown { .. },
            ) => (
                State::ShutDown,
                vec![
                    Action::CancelPending,
                    Action::Publish(CodexServiceAvailability::ShutDown),
                ],
            ),

            (
                state @ (State::Starting { .. } | State::Up { .. } | State::Reconnecting { .. }),
                Event::Restart,
            ) => {
                self.forget_crashes();
                (state, Vec::new())
            }
            (State::Starting { launch, recovery }, Event::Started { at, kind, .. }) => {
                self.kind = kind;
                let mut actions = vec![Action::AdoptStart { launch }];
                if let Some(cause) = recovery {
                    actions.push(Action::ReportRecovered(cause));
                }
                actions.push(Action::Publish(CodexServiceAvailability::Up));
                (
                    State::Up {
                        launch,
                        dial: launch,
                        attempt: 0,
                        since: at,
                        draining: None,
                        silence: None,
                    },
                    actions,
                )
            }
            (State::Starting { launch, recovery }, Event::StartFailed { at, failure, .. }) => {
                let end = self.lasting_end(None);
                let process_exited = matches!(
                    failure.as_ref(),
                    CodexError::Transport { cause: Some(cause), .. }
                        if cause.is::<ExitBeforeAnswer>()
                );
                self.fail_start(
                    recovery,
                    at,
                    FailedStart {
                        failure,
                        process_exited,
                    },
                    vec![Action::TearDown {
                        ticket: launch,
                        end,
                    }],
                )
            }
            // The start's own connection or process ended before it was up: the start fails, and
            // its outcome, stale once it arrives, is torn down.
            (
                State::Starting { launch, recovery },
                Event::Dropped {
                    dial,
                    wall_at,
                    is_unwaited_process_gone,
                    ..
                },
            ) if dial == launch => {
                let failure = Arc::new(CodexError::Transport {
                    detail: "The Codex service's connection closed while it was starting."
                        .to_owned(),
                    cause: None,
                });
                self.fail_start(
                    recovery,
                    wall_at,
                    FailedStart {
                        failure,
                        process_exited: is_unwaited_process_gone,
                    },
                    vec![Action::CancelPending],
                )
            }
            (State::Starting { launch, recovery }, Event::ProcessExited { launch: ended, at })
                if ended == launch =>
            {
                let failure = Arc::new(CodexError::Transport {
                    detail: "The Codex service ended before it answered.".to_owned(),
                    cause: None,
                });
                self.fail_start(
                    recovery,
                    at,
                    FailedStart {
                        failure,
                        process_exited: true,
                    },
                    vec![Action::CancelPending],
                )
            }
            // A login can change after startup has already read the previous account.
            // Wait for that exact start's teardown before launching its successor.
            (State::Starting { launch, .. }, Event::PlannedRestart)
                if self.kind == CodexServiceKind::Account && !self.is_replaced =>
            {
                (
                    State::Stopping {
                        launch,
                        then: StoppingThen::Starting,
                        end: LastingServiceEnd::Stop,
                    },
                    vec![
                        Action::CancelPending,
                        Action::Publish(CodexServiceAvailability::Stopping),
                    ],
                )
            }
            (State::Starting { launch, .. }, Event::Stop) => (
                State::Stopping {
                    launch,
                    then: StoppingThen::Stopped,
                    end: self.lasting_end(None),
                },
                vec![
                    Action::CancelPending,
                    Action::Publish(CodexServiceAvailability::Stopping),
                ],
            ),
            (State::Starting { launch, .. }, Event::Shutdown { intent }) => (
                State::Stopping {
                    launch,
                    then: StoppingThen::ShutDown,
                    end: self.lasting_end(Some(intent)),
                },
                vec![
                    Action::CancelPending,
                    Action::Publish(CodexServiceAvailability::Stopping),
                ],
            ),

            (
                State::Up {
                    launch,
                    dial,
                    attempt,
                    since,
                    silence,
                    ..
                },
                Event::Dropped {
                    dial: dropped,
                    at,
                    is_unwaited_process_gone,
                    ..
                },
            ) if dropped == dial => {
                if is_unwaited_process_gone && self.kind.is_daemons_own() {
                    return self.crash(
                        None,
                        None,
                        None,
                        vec![Action::Disconnect {
                            is_process_gone: true,
                        }],
                    );
                }
                let is_stable = at.saturating_duration_since(since) >= RECONNECT_STABLE_UPTIME;
                let mut actions = vec![
                    Action::Disconnect {
                        is_process_gone: false,
                    },
                    Action::ReportDropped,
                ];
                // A watch already running since an unanswered request goes on: the silence began
                // then.
                let silence = match silence {
                    Some(ticket) => Some(ticket),
                    None => self.watch_silence(&mut actions, Duration::ZERO),
                };
                self.redial(
                    launch,
                    if is_stable { 0 } else { attempt },
                    silence,
                    actions,
                )
            }
            (State::Up { launch, .. }, Event::ProcessExited { launch: ended, at })
                if ended == launch =>
            {
                self.crash(
                    Some(at),
                    None,
                    None,
                    vec![Action::Disconnect {
                        is_process_gone: true,
                    }],
                )
            }
            (
                State::Up {
                    launch,
                    dial,
                    attempt,
                    since,
                    silence,
                    ..
                },
                Event::Draining {
                    dial: draining,
                    message,
                },
            ) if draining == dial => (
                State::Up {
                    launch,
                    dial,
                    attempt,
                    since,
                    draining: Some(message),
                    silence,
                },
                Vec::new(),
            ),
            // A request went unanswered on the open connection: the silence watch counts from the
            // send of the oldest request still unanswered or the service's last frame, whichever
            // came later, unless one already runs, so a later request's timeout never pushes its
            // end out. A joined service has no watch; its connection reports it to its waits.
            (
                State::Up {
                    launch,
                    dial,
                    attempt,
                    since,
                    draining,
                    silence: None,
                },
                Event::RequestTimedOut {
                    dial: timed_out,
                    silent_for,
                },
            ) if timed_out == dial => {
                let mut actions = Vec::new();
                let silence = self.watch_silence(&mut actions, silent_for);
                (
                    State::Up {
                        launch,
                        dial,
                        attempt,
                        since,
                        draining,
                        silence,
                    },
                    actions,
                )
            }
            // The service sent something on the connection: its silence is over, and a wait that
            // slept through it, a joined service's above all, which no watch ends, reads again.
            (
                State::Up {
                    launch,
                    dial,
                    attempt,
                    since,
                    draining,
                    ..
                },
                Event::Answered { dial: answered },
            ) if answered == dial => (
                State::Up {
                    launch,
                    dial,
                    attempt,
                    since,
                    draining,
                    silence: None,
                },
                vec![Action::Publish(CodexServiceAvailability::Up)],
            ),
            // A terminal can answer the handshake and refuse the verification read.
            // End the old silence watch without publishing an unverified connection.
            (
                State::Reconnecting {
                    launch,
                    dial,
                    attempt,
                    ..
                },
                Event::Answered { dial: answered },
            ) if answered == dial && self.kind == CodexServiceKind::Terminal => (
                State::Reconnecting {
                    launch,
                    dial,
                    attempt,
                    silence: None,
                },
                Vec::new(),
            ),
            // The service answered nothing for the whole limit: the daemon ends it, and its end
            // is a crash once the stop is done.
            (
                State::Up {
                    launch,
                    silence: Some(watched),
                    ..
                }
                | State::Reconnecting {
                    launch,
                    silence: Some(watched),
                    ..
                },
                Event::SilenceElapsed {
                    ticket,
                    at,
                    silent_for,
                },
            ) if ticket == watched => Self::stop(
                launch,
                StoppingThen::SilentEnd { at, silent_for },
                LastingServiceEnd::Stop,
                vec![Action::CancelPending],
            ),
            (State::Up { launch, .. }, Event::Stop) => Self::stop(
                launch,
                StoppingThen::Stopped,
                self.lasting_end(None),
                Vec::new(),
            ),
            (State::Up { launch, .. }, Event::Shutdown { intent }) => Self::stop(
                launch,
                StoppingThen::ShutDown,
                self.lasting_end(Some(intent)),
                Vec::new(),
            ),
            // Preserve active turns. Before recovery exists even a retained process may be
            // answering, so wait for Codex's own graceful drain instead of forcing a stop.
            (state @ State::Up { launch, .. }, Event::PersonalHomeChanged { drain })
                if !self.is_replaced && self.kind == CodexServiceKind::Account =>
            {
                if drain {
                    Self::stop(
                        launch,
                        StoppingThen::Starting,
                        LastingServiceEnd::Drain,
                        Vec::new(),
                    )
                } else {
                    (state, vec![Action::BeginPlannedRestart])
                }
            }
            // A replaced service serves only until it is retired: no third service follows it.
            (state @ State::Up { .. }, Event::PlannedRestart) if self.is_replaced => {
                (state, Vec::new())
            }
            (State::Reconnecting { launch, .. }, Event::PlannedRestart)
                if !self.is_replaced && self.kind == CodexServiceKind::Account =>
            {
                Self::stop(
                    launch,
                    StoppingThen::Starting,
                    LastingServiceEnd::Stop,
                    vec![Action::CancelPending],
                )
            }
            (state @ State::Up { launch, .. }, Event::PlannedRestart) => match self.kind {
                CodexServiceKind::Account => Self::stop(
                    launch,
                    StoppingThen::Starting,
                    LastingServiceEnd::Stop,
                    Vec::new(),
                ),
                // A transient service serves only its holders: none follows it.
                CodexServiceKind::Transient => (state, Vec::new()),
                CodexServiceKind::Terminal => (state, vec![Action::BeginPlannedRestart]),
                CodexServiceKind::Joined => self.redial(
                    launch,
                    0,
                    None,
                    vec![Action::Disconnect {
                        is_process_gone: false,
                    }],
                ),
            },
            (state @ State::Up { dial, .. }, Event::LastConversationClosed) => {
                if self.kind == CodexServiceKind::Joined {
                    (state, vec![Action::CheckJoinedServiceFree { dial }])
                } else {
                    (state, Vec::new())
                }
            }
            (State::Up { dial, .. }, Event::JoinedServiceFreed { dial: freed })
                if freed == dial && self.kind == CodexServiceKind::Joined =>
            {
                self.start(
                    None,
                    vec![Action::Disconnect {
                        is_process_gone: true,
                    }],
                )
            }

            (
                State::Reconnecting {
                    launch,
                    dial,
                    attempt,
                    ..
                },
                Event::Reconnected { at, .. },
            ) => (
                State::Up {
                    launch,
                    dial,
                    attempt: attempt.saturating_add(1),
                    since: at,
                    draining: None,
                    silence: None,
                },
                vec![
                    Action::AdoptDial { dial },
                    Action::ReportRecovered(CodexServiceRecoveryCause::Reconnect),
                    Action::Publish(CodexServiceAvailability::Up),
                ],
            ),
            (
                State::Reconnecting {
                    launch,
                    dial,
                    attempt,
                    silence,
                },
                Event::ReconnectFailed {
                    dial: failed,
                    is_listening,
                    is_unwaited_process_gone,
                },
            ) if failed == dial => match (self.kind, is_unwaited_process_gone) {
                // Nothing answers where Codex's own service was: the folder is free to start the
                // daemon's own, and that service's end is the conversations' crash.
                (CodexServiceKind::Joined, _) if !is_listening => self.start(
                    Some(CodexServiceRecoveryCause::Crash),
                    vec![Action::Disconnect {
                        is_process_gone: true,
                    }],
                ),
                // Codex's own service listens and does not answer: redialed, never ended, and its
                // waits told.
                (CodexServiceKind::Joined, _) => self.redial(
                    launch,
                    attempt.saturating_add(1),
                    silence,
                    vec![Action::ReportUnanswered],
                ),
                // The daemon's own process is gone: its end is a crash.
                (
                    CodexServiceKind::Account
                    | CodexServiceKind::Transient
                    | CodexServiceKind::Terminal,
                    is_process_gone @ true,
                ) => self.crash(
                    None,
                    None,
                    None,
                    vec![Action::Disconnect { is_process_gone }],
                ),
                (
                    CodexServiceKind::Account
                    | CodexServiceKind::Transient
                    | CodexServiceKind::Terminal,
                    false,
                ) => self.redial(launch, attempt.saturating_add(1), silence, Vec::new()),
            },
            (State::Reconnecting { launch, .. }, Event::ProcessExited { launch: ended, at })
                if ended == launch =>
            {
                self.crash(
                    Some(at),
                    None,
                    None,
                    vec![
                        Action::CancelPending,
                        Action::Disconnect {
                            is_process_gone: true,
                        },
                    ],
                )
            }
            (State::Reconnecting { launch, .. }, Event::Stop) => Self::stop(
                launch,
                StoppingThen::Stopped,
                self.lasting_end(None),
                vec![Action::CancelPending],
            ),
            (State::Reconnecting { launch, .. }, Event::Shutdown { intent }) => Self::stop(
                launch,
                StoppingThen::ShutDown,
                self.lasting_end(Some(intent)),
                vec![Action::CancelPending],
            ),

            (State::Restarting { wait }, Event::WaitElapsed { wait: elapsed })
                if elapsed == wait =>
            {
                self.start(Some(CodexServiceRecoveryCause::Crash), Vec::new())
            }
            (State::Restarting { .. }, Event::Stop) => (
                State::Stopped,
                vec![
                    Action::CancelPending,
                    Action::Publish(CodexServiceAvailability::Stopped),
                ],
            ),
            (State::Restarting { .. }, Event::Restart) => {
                self.forget_crashes();
                self.start(
                    Some(CodexServiceRecoveryCause::Crash),
                    vec![Action::CancelPending],
                )
            }

            // Keep the terminal cause until a real restart changes availability.
            (State::CrashLoop, Event::Start) => (State::CrashLoop, Vec::new()),
            (State::CrashLoop, Event::Restart) if self.is_replaced => {
                (State::CrashLoop, Vec::new())
            }
            (State::CrashLoop, Event::Restart) => {
                self.forget_crashes();
                self.start(Some(CodexServiceRecoveryCause::LoopRestart), Vec::new())
            }

            (State::Stopping { launch, then, .. }, Event::StopDone { ticket, result })
                if ticket == launch =>
            {
                // A failed stop keeps its pin for recovery. Never rejoin it under a new
                // launch or tell the waiting caller that a planned restart succeeded.
                if then != StoppingThen::ShutDown
                    && let Err(failure) = result
                {
                    return (
                        State::Stopped,
                        vec![Action::Publish(CodexServiceAvailability::StartFailed(
                            failure,
                        ))],
                    );
                }
                match then {
                    // A replaced service's stop ends it, its home's socket the second's, and its
                    // record goes with what its last start left.
                    StoppingThen::Stopped | StoppingThen::Starting if self.is_replaced => (
                        State::Stopped,
                        vec![
                            Action::RetireRecord,
                            Action::Publish(CodexServiceAvailability::Stopped),
                        ],
                    ),
                    StoppingThen::Stopped => (
                        State::Stopped,
                        vec![Action::Publish(CodexServiceAvailability::Stopped)],
                    ),
                    StoppingThen::Starting => self.start(None, Vec::new()),
                    StoppingThen::SilentEnd { at, silent_for } => {
                        self.crash(Some(at), None, Some(silent_for), Vec::new())
                    }
                    StoppingThen::ShutDown => (
                        State::ShutDown,
                        vec![Action::Publish(CodexServiceAvailability::ShutDown)],
                    ),
                }
            }
            // The outcome of a start a stop stood down: torn down, which ends the stop.
            (
                state @ State::Stopping { end, .. },
                Event::Started { launch: ticket, .. } | Event::StartFailed { launch: ticket, .. },
            ) => (state, vec![Action::TearDown { ticket, end }]),
            (
                State::Stopping { launch, then, end },
                event @ (Event::Start | Event::Restart | Event::Stop | Event::Shutdown { .. }),
            ) => {
                let then = match (then, &event) {
                    (StoppingThen::ShutDown, _) | (_, Event::Shutdown { .. }) => {
                        StoppingThen::ShutDown
                    }
                    (_, Event::Stop) => StoppingThen::Stopped,
                    // A caller's start waits for the restart the silent end leads to.
                    (silent @ StoppingThen::SilentEnd { .. }, _) => silent,
                    (_, _) => StoppingThen::Starting,
                };
                if matches!(event, Event::Restart) {
                    self.forget_crashes();
                }
                let actions = if matches!(event, Event::Start) && then == StoppingThen::ShutDown {
                    vec![Action::Publish(CodexServiceAvailability::Stopping)]
                } else {
                    Vec::new()
                };
                (State::Stopping { launch, then, end }, actions)
            }

            (State::ShutDown, Event::Start) => (
                State::ShutDown,
                vec![Action::Publish(CodexServiceAvailability::ShutDown)],
            ),

            // Anything else changes nothing: an empty stale outcome, an end a stop awaits, an ask.
            (state, _) => (state, Vec::new()),
        }
    }
}

// Whether `state` names the outcome under `ticket` as its own.
fn state_names_outcome(state: &SupervisorState, ticket: u64) -> bool {
    match state {
        SupervisorState::Starting { launch, .. } | SupervisorState::Stopping { launch, .. } => {
            *launch == ticket
        }
        SupervisorState::Reconnecting { dial, .. } => *dial == ticket,
        SupervisorState::Stopped
        | SupervisorState::Up { .. }
        | SupervisorState::Restarting { .. }
        | SupervisorState::CrashLoop
        | SupervisorState::ShutDown => false,
    }
}
