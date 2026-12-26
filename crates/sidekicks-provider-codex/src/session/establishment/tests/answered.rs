//! A lead the restart held, continued once the person answered: the turn the adoption starts for
//! it holds Codex's continuation words and the answers, and a continuation Codex still runs for it
//! is held and owed a steer of the answers under this delivery attempt's own id.

use serde_json::{Value, json};
use sidekicks_contracts::approval::{ApprovalDecision, ApprovalRequestId};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::turn::ProviderTurnId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_provider::driver::session_control::ProviderTurnAnswer;
use sidekicks_provider::driver::session_control::held_run_continue::{
    ContinueAnswer, ContinueEntry, HeldRunContinue,
};
use sidekicks_provider::driver::test_registry::new_run_id;
use sidekicks_provider::runtime_binding::test_store::test_provider_account_id;

use super::adoption::{
    AdoptionScript, CONTINUATION_TURN, ROOT_TURN, RouteScript, adopt_continuing, lead_run,
    page_turn,
};
use crate::service::supervisor::test_service::start_scripted_joined_service;
use crate::session::test_fixture::TestCodexSession;

// The line the person's approval of `npm publish` reads as in the continuation.
const ANSWER_LINE: &str = "You asked to approve Bash: npm publish. The person approved it.";

// A running lead whose continuation Codex still runs on a joined service is sent no turn: the
// continuation is held, so its end leaves the lead live, and the adoption owes it a steer of the
// answer with a fresh client id, the lead answered still running. Killed by reusing the
// card key, by the hold left off (the continuation's end would end the run before the answer
// reached it), and by the lead answered not still running (the queue gives the answer back while
// the steer carries it, so it goes twice).
#[tokio::test(start_paused = true)]
async fn an_answer_reaches_a_running_continuation_as_a_keyed_steer() {
    let service = start_scripted_joined_service(Some(test_provider_account_id()));
    let mut session = TestCodexSession::start_on(service).await;
    let run_id = new_run_id();
    let card = new_card();
    let mut lead = lead_run(run_id, RunState::Running);
    lead.open_turns[0].provider_turn_id =
        Some(ProviderTurnId::new(CONTINUATION_TURN.to_owned()).expect("a turn id"));

    let adoption = adopt_continuing(
        &mut session,
        vec![lead],
        Some(approved_publish(run_id, card)),
        AdoptionScript {
            route: RouteScript::Verified,
            ..AdoptionScript::loaded_active(
                json!([page_turn(CONTINUATION_TURN, "inProgress", ROOT_TURN)]),
                page_turn(CONTINUATION_TURN, "inProgress", ROOT_TURN),
            )
        },
    )
    .await;

    assert_eq!(adoption.turn_starts, Vec::<Value>::new());
    assert_eq!(adoption.answer_of(run_id), ProviderTurnAnswer::StillRunning);
    let mut established = adoption.established.expect("the session is established");
    assert!(
        established
            .record
            .held_continuation_turn_ids
            .contains(CONTINUATION_TURN)
    );
    let steer = established
        .take_answer_steer()
        .expect("the continuation is owed the answer");
    assert_eq!(steer.run_id, run_id);
    assert_eq!(steer.turn_id, CONTINUATION_TURN);
    assert_ne!(
        steer.target.answer.message_id,
        QueueItemId::new(card.text().as_str()).expect("a card's id is a UUID")
    );
    assert!(steer.answer_text.ends_with(ANSWER_LINE));
}

// The continue of lead `run_id` the person's approval of its `npm publish` card `card` owes.
fn approved_publish(run_id: RunId, card: ApprovalRequestId) -> HeldRunContinue {
    HeldRunContinue {
        dispatch: None,
        lead_run_id: run_id,
        entries: vec![ContinueEntry {
            run_id,
            subagent_id: None,
            answer: ContinueAnswer::Approval {
                approval_request_id: card,
                subject: "npm publish".to_owned(),
                tool_name: Some("Bash".to_owned()),
                decision: ApprovalDecision::Approved,
                decline_reason: None,
                edited_action: None,
            },
        }],
        missed_fires: Vec::new(),
    }
}

fn new_card() -> ApprovalRequestId {
    ApprovalRequestId::try_from(mint_uuid_v7()).expect("a minted UUID is an ask's id")
}
