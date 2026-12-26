//! The person's answers that reach their held lead by neither the steer nor their own turn fail
//! the lead's run as a provider failure and go back to the queue.

use std::time::Duration;

use serde_json::json;
use sidekicks_provider::driver::test_registry::new_message_id;
use sidekicks_provider::run::state_entry::RunStateEntry;
use sidekicks_std::mutex_lock::lock;

use super::{CodexAnswerSteer, CodexAnswerTarget};
use crate::run::routes::CodexRunBinding;
use crate::service::hook_listing::HookAdmission;
use crate::session::establishment::continuation::CODEX_CONTINUATION_TEXT;
use crate::session::test_fixture::TestCodexSession;

// How long the test waits before it calls the steer's flow hung.
const DEADLOCK_BOUND: Duration = Duration::from_secs(10);

// The answers' words the test's steer carries.
const ANSWER_TEXT: &str = "You asked to approve Bash: npm publish. The person approved it.";

// A lead whose held continuation ended before the answers' steer was sent is owed their own
// turn; when Codex refuses that turn, the run fails as a provider failure and the queue is told to
// give the answers back. Killed by the failure only logged (the run never moves and the queue is
// never told, so the lead is left running with its answers claimed).
#[tokio::test]
async fn a_refused_answer_turn_fails_the_lead_and_gives_its_answers_back() {
    let mut session = TestCodexSession::start().await;
    let binding_id = session.record_binding().await;
    let run_id = session.admit_run().await;
    let session_id = session.task.record.session_id;
    let hand = sidekicks_provider::runtime_binding::store::mint_runtime_binding_id();
    session
        .task
        .record
        .answer_turn_owed_run_ids
        .insert(run_id, hand.clone());
    let steers = session.answer_steers();
    session.task.record.binding_id = Some(binding_id.clone());
    let connection = session
        .scripted
        .service
        .connection()
        .expect("the scripted dial");
    let record = &mut session.task.record;
    record.thread_settings.hook_admission = Some(
        HookAdmission::capture(&record.service, &connection, &record.provider_account_id)
            .expect("the opening's login"),
    );
    let target = CodexAnswerTarget::capture(
        record,
        &connection,
        CodexRunBinding {
            session_id,
            binding_id,
            agent_id: session.daemon_turn_bindings.agent_id,
            step_bound: None,
        },
        hand,
        new_message_id(),
        None,
        None,
    )
    .expect("the held conversation owns the answer");
    let steer = CodexAnswerSteer {
        run_id,
        turn_id: "turn-1".to_owned(),
        answer_text: ANSWER_TEXT.to_owned(),
        target,
    };
    let inbound = session.task.record.inbound.clone();
    let script = &mut session.scripted.script;
    let refused = async {
        let sent = script.next_sent().await;
        assert_eq!(sent["method"], "turn/start");
        script.send(&json!({
            "jsonrpc": "2.0",
            "id": sent["id"],
            "error": {"code": -32600, "message": "the turn is refused"},
        }));
        sent
    };

    let (carried, sent) = tokio::time::timeout(
        DEADLOCK_BOUND,
        session
            .task
            .drive(async { tokio::join!(steers.deliver(steer, &inbound), refused) }),
    )
    .await
    .expect("the answers' turn is refused");

    assert!(carried.is_none());
    let text = sent["params"]["input"][0]["text"]
        .as_str()
        .expect("the turn holds words");
    assert!(text.starts_with(CODEX_CONTINUATION_TEXT), "{text}");
    assert!(text.ends_with(ANSWER_TEXT), "{text}");
    let moves = session.engine.moves_of_run(run_id);
    assert!(
        matches!(moves.as_slice(), [RunStateEntry::Failed { .. }]),
        "{moves:?}"
    );
    assert_eq!(*lock(&session.queue.continues_given_back), [run_id]);
    assert!(session.task.record.answer_turn_owed_run_ids.is_empty());
}
