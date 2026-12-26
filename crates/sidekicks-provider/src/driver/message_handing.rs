//! How a provider takes a message sent while its run's turn runs, which each driver declares and
//! the run queue reads to hand, withdraw and keep waiting messages.

/// How a provider takes a message sent while its run's turn runs; each fact drives one path of
/// the run queue on its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MessageHanding {
    /// When the queue hands a waiting message to the running turn.
    pub hands_at: HandMoment,
    /// Whether the queue can hand a plan's build instruction to a running turn.
    pub hands_plan_at: PlanHandMoment,
    /// Whether a handed message the provider has not read can be withdrawn ahead of a change.
    pub can_withdraw: bool,
    /// Whether the provider's process keeps a handed message past its run's end, for a turn it
    /// starts with it.
    pub kept_by_process: bool,
    /// Whether the provider reads a message marked priority ahead of what it holds, at its turn's
    /// next step, so a person's `Send now` needs no interrupt.
    pub reads_priority_message: bool,
    /// When the queue hands a message sent while the run waits on the person, which goes as the
    /// run's next turn, and whether it hands a review waiting behind the running turn during it.
    pub hands_next_turn_at: NextTurnHandMoment,
}

/// When a provider can take the instruction to build an accepted plan.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlanHandMoment {
    /// The driver checks the active turn's mode before steering the instruction into it.
    DuringBuild,
    /// The instruction opens its own turn.
    AtTurnEnd,
}

/// When the run queue hands a message for the run's next turn, sent while the run waits on the
/// person, or a review waiting behind the running turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NextTurnHandMoment {
    /// At the turn's end: the queue holds it until then, and a review opens a run of its own.
    AtTurnEnd,
    /// During the turn, marked to wait for its end: the provider keeps it out of the running turn
    /// and runs it next, ahead of any turn it would start by itself then, such as a due job's; a
    /// review then runs as that turn, a run of its own.
    DuringTurn,
}

/// When the run queue hands a waiting message to a running turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HandMoment {
    /// At once, the provider holding it to its own next step.
    AtOnce,
    /// At the turn's next tool boundary, the daemon holding it until then.
    AtToolBoundary,
}
