use super::{
    PendingInterrupt, RestartDecision, RestartFacts, RestartSettlement, RestartTurnEnd,
    ResumedRunMove, decide_restart_settlement, decide_resumed_move,
};
use crate::interventions::store::UnresolvedInterventionState;
use crate::run::read::{LiveRun, RunRead};
use rstest::rstest;
use sidekicks_contracts::orchestration::InterruptReason;
use sidekicks_contracts::run::control::StopTrigger;
use sidekicks_contracts::run::events::{DaemonInterventionActor, InterventionActor, TurnEndCause};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::intervention::{
    InterruptInterventionRecord, InterventionId, RunLimit,
};
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::wire::id::{ClientUuid, mint_uuid_v7};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_provider::driver::session_control::ProviderTurnAnswer;
use sidekicks_store::database::writer::test_file::test_session_id;

// The restart preserves queued work and a lead's pause, and resolves competing stops by their
// recorded kind and priority.
#[rstest]
#[case::queued_behind_a_message(RunState::Queued, false, &[], None, true, false, None)]
#[case::queued_with_nothing_to_start_it(
    RunState::Queued,
    false,
    &[],
    None,
    false,
    false,
    Some(RestartDecision {
        settlement: RestartSettlement::Failed,
        open_turn_end: None,
        turn_cause: TurnEndCause::DaemonRestart,
    })
)]
#[case::person_naming_step_limit(
    RunState::Paused,
    false,
    &[r#"{"limit":"stepLimit"}"#, r#"{"pending":"returnToDraft","reason":"stepLimit"}"#],
    None,
    false,
    false,
    Some(interrupted(None))
)]
#[case::token_limit_beside_a_pending_spend_limit(
    RunState::Running,
    false,
    &[r#"{"limit":"spendLimit"}"#, r#"{"limit":"tokenLimit"}"#],
    None,
    false,
    false,
    Some(stopped_at_token_limit())
)]
#[case::person_interrupt_beside_an_owed_token_limit(
    RunState::Running,
    false,
    &[r#"{"pending":"nextTurn"}"#],
    Some(RunLimit::TokenLimit),
    false,
    false,
    Some(stopped_at_token_limit())
)]
#[case::person_interrupt_beside_an_owed_step_limit(
    RunState::Running,
    false,
    &[r#"{"pending":"nextTurn"}"#],
    Some(RunLimit::StepLimit),
    false,
    false,
    Some(interrupted(None))
)]
#[case::spend_limit_beside_a_pending_step_limit(
    RunState::Running,
    false,
    &[r#"{"limit":"stepLimit"}"#, r#"{"limit":"spendLimit"}"#],
    Some(RunLimit::StepLimit),
    false,
    false,
    Some(interrupted(Some(InterruptReason::SpendLimit)))
)]
#[case::held_child_paused(
    RunState::Paused,
    true,
    &[],
    None,
    false,
    false,
    Some(interrupted(Some(InterruptReason::DaemonRestart)))
)]
#[case::paused_lead(RunState::Paused, false, &[], None, false, false, None)]
#[case::pausing_lead(
    RunState::Pausing,
    false,
    &[],
    None,
    false,
    false,
    Some(ends(RestartSettlement::Paused, RestartTurnEnd::Interrupted))
)]
#[case::step_limit_owed(
    RunState::Running,
    false,
    &[],
    Some(RunLimit::StepLimit),
    false,
    false,
    Some(interrupted(Some(InterruptReason::StepLimit)))
)]
#[case::helper_of_a_stopping_lead_waiting_for_approval(
    RunState::WaitingForApproval,
    true,
    &[],
    None,
    false,
    true,
    Some(interrupted(Some(InterruptReason::DaemonRestart)))
)]
#[case::running(RunState::Running, false, &[], None, false, false, Some(failed_with_its_turn()))]
fn a_restart_settles_each_live_run_by_what_it_was_waiting_on(
    #[case] state: RunState,
    #[case] has_parent: bool,
    #[case] pending_records: &[&str],
    #[case] owed_limit: Option<RunLimit>,
    #[case] has_queued_item: bool,
    #[case] is_stopping: bool,
    #[case] expected: Option<RestartDecision>,
) {
    let run = live_run(state, has_parent);
    let facts = RestartFacts {
        pending_interrupts: pending_interrupts(pending_records),
        owed_limit,
        turn_cuts: Vec::new(),
        is_stopping,
        has_queued_item,
        is_refusal_waiting: false,
    };

    assert_eq!(decide_restart_settlement(&run, &facts), expected);
}

// The restart must hand a pending stop again if its turn still runs, or settle the run if it
// cannot. A provider waiting on a person does not imply that the turn is gone.
#[rstest]
#[case::stopping_starting_still_running(
    RunState::Starting,
    false,
    true,
    ProviderTurnAnswer::StillRunning,
    ResumedRunMove::Running
)]
#[case::stopping_waiting_for_approval_still_running(
    RunState::WaitingForApproval,
    false,
    true,
    ProviderTurnAnswer::StillRunning,
    ResumedRunMove::Running
)]
#[case::stopping_waiting_for_input_still_running(
    RunState::WaitingForInput,
    false,
    true,
    ProviderTurnAnswer::StillRunning,
    ResumedRunMove::Running
)]
#[case::stopping_pausing_still_running(
    RunState::Pausing,
    false,
    true,
    ProviderTurnAnswer::StillRunning,
    ResumedRunMove::Running
)]
#[case::stopping_pausing_gone(
    RunState::Pausing,
    false,
    true,
    ProviderTurnAnswer::Gone,
    ResumedRunMove::TurnGone
)]
#[case::stopping_paused_still_running(
    RunState::Paused,
    false,
    true,
    ProviderTurnAnswer::StillRunning,
    ResumedRunMove::TurnGone
)]
#[case::queued_still_running(
    RunState::Queued,
    false,
    true,
    ProviderTurnAnswer::StillRunning,
    ResumedRunMove::Left
)]
#[case::held_lead_running_waiting(
    RunState::Running,
    false,
    false,
    ProviderTurnAnswer::Waiting,
    ResumedRunMove::Left
)]
#[case::paused_child_waiting(
    RunState::Paused,
    true,
    false,
    ProviderTurnAnswer::Waiting,
    ResumedRunMove::Left
)]
#[case::moved_pausing_lead_waiting(
    RunState::Pausing,
    false,
    false,
    ProviderTurnAnswer::Waiting,
    ResumedRunMove::Left
)]
fn a_pending_stop_wins_over_the_resume_before_any_pause(
    #[case] state_before: RunState,
    #[case] is_child: bool,
    #[case] is_stopping: bool,
    #[case] answer: ProviderTurnAnswer,
    #[case] expected: ResumedRunMove,
) {
    assert_eq!(
        decide_resumed_move(state_before, is_child, is_stopping, answer),
        expected
    );
}

fn ends(settlement: RestartSettlement, turn_end: RestartTurnEnd) -> RestartDecision {
    RestartDecision {
        settlement,
        open_turn_end: Some(turn_end),
        turn_cause: TurnEndCause::DaemonRestart,
    }
}

// A live run `state`, a child where `has_parent`, as a restart or a stop finds it.
fn live_run(state: RunState, has_parent: bool) -> LiveRun {
    LiveRun {
        run_id: RunId::try_from(mint_uuid_v7()).expect("a minted UUID is a run id"),
        run: RunRead {
            version: 4,
            session_id: test_session_id(),
            state,
        },
        parent_run_id: has_parent
            .then(|| RunId::try_from(mint_uuid_v7()).expect("a minted UUID is a run id")),
        reached_by: None,
        independent_owner: None,
    }
}

// Each record as the interrupt a restart or a stop finds pending.
fn pending_interrupts(pending_records: &[&str]) -> Vec<PendingInterrupt> {
    pending_records
        .iter()
        .map(|record| PendingInterrupt {
            intervention_id: InterventionId::try_from(mint_uuid_v7())
                .expect("a minted UUID is an intervention id"),
            state: UnresolvedInterventionState::Accepted,
            authorized: true,
            actor: InterventionActor::Daemon(DaemonInterventionActor::Value),
            record: serde_json::from_str::<InterruptInterventionRecord>(record)
                .expect("the test's record reads as stored"),
            expected_run_version: SafeInt::new(4).expect("a test version"),
            client_idempotency_key: ClientUuid::new(mint_uuid_v7().to_string())
                .expect("a minted UUID is a client key"),
        })
        .collect()
}

fn stopped_at_token_limit() -> RestartDecision {
    ends(
        RestartSettlement::Stopped {
            trigger: StopTrigger::TokenLimit,
        },
        RestartTurnEnd::Interrupted,
    )
}

fn interrupted(trigger: Option<InterruptReason>) -> RestartDecision {
    ends(
        RestartSettlement::Interrupted { trigger },
        RestartTurnEnd::Interrupted,
    )
}

fn failed_with_its_turn() -> RestartDecision {
    ends(RestartSettlement::Failed, RestartTurnEnd::Failed)
}
