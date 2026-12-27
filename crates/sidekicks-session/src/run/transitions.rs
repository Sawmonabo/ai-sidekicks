//! Every move a run's state may make: the one table the engine checks a change against before it
//! writes, and the event types that end a run.

use std::sync::LazyLock;

use sidekicks_contracts::run::events::RunStateChangeState;
use sidekicks_contracts::run::state::{RUN_TERMINAL_STATES, RunState};
use sidekicks_contracts::transcript::run_facts::RunStateEventType;
use sidekicks_store::database::sql_list::sql_list_of;
use strum::VariantArray as _;

/// Whether `event_type` enters a terminal state.
pub fn is_run_terminal_event_type(event_type: &str) -> bool {
    RunStateEventType::from_wire_name(event_type).is_some_and(|known| known.state().is_terminal())
}

/// The terminal states as a SQL list of quoted words, for a `state IN (…)` condition.
pub static RUN_TERMINAL_STATES_SQL: LazyLock<String> =
    LazyLock::new(|| sql_list_of(RUN_TERMINAL_STATES.map(<&'static str>::from)));

/// The states from which a run may move to `to`, in the states' declared order.
pub(crate) fn states_that_may_enter(to: RunStateChangeState) -> Vec<RunState> {
    RunState::VARIANTS
        .iter()
        .copied()
        .filter(|from| is_transition_allowed(*from, to))
        .collect()
}

/// Whether a run in `from` may move to `to`.
pub(crate) fn is_transition_allowed(from: RunState, to: RunStateChangeState) -> bool {
    next_states(from).contains(&to)
}

// The states each state may move to. A move several triggers share, such as `running -> failed`
// on an error during execution or at a restart, is one entry; the token limit's stop is the one
// way into `stopped` from a waiting or pausing state, `queued -> stopped` is taken by the person's
// stop of the service, by the removal of every message a queued run waited for and by a queued run
// that gave the session's turn to a turn its provider started, and `starting -> stopped` is a
// start that gave it so.
fn next_states(from: RunState) -> &'static [RunStateChangeState] {
    use RunStateChangeState as Next;
    match from {
        RunState::Queued => &[Next::Starting, Next::Failed, Next::Stopped],
        RunState::Starting => &[
            Next::Running,
            Next::Failed,
            Next::Interrupted,
            Next::WaitingForInput,
            Next::Stopped,
        ],
        // A paused helper, or a held lead the person continued, whose continue of the lead the
        // restart held failed goes back to its pause, as an answered wait goes back to its wait.
        RunState::Running => &[
            Next::WaitingForApproval,
            Next::WaitingForInput,
            Next::Pausing,
            Next::Paused,
            Next::Interrupted,
            Next::Completed,
            Next::Failed,
            Next::Stopped,
        ],
        RunState::WaitingForApproval => &[
            Next::Running,
            Next::Interrupted,
            Next::Failed,
            Next::WaitingForInput,
            Next::Stopped,
        ],
        RunState::WaitingForInput => &[
            Next::Paused,
            Next::Running,
            Next::Interrupted,
            Next::Failed,
            Next::Stopped,
        ],
        // A provider can finish without another tool call, or after losing the held call.
        RunState::Paused => &[
            Next::Running,
            Next::Completed,
            Next::Interrupted,
            Next::Failed,
            Next::WaitingForInput,
            Next::Stopped,
        ],
        RunState::Pausing => &[
            Next::Completed,
            Next::WaitingForInput,
            Next::Paused,
            Next::Running,
            Next::Interrupted,
            Next::Failed,
            Next::Stopped,
        ],
        // A send into an ended helper starts a new run, so a final state has no way out.
        RunState::Completed | RunState::Stopped | RunState::Failed => &[],
        RunState::Interrupted => &[Next::Running, Next::Stopped],
    }
}
