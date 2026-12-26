use std::sync::Arc;
use std::time::Duration;

use rstest::rstest;
use serde_json::{Value, json};
use sidekicks_contracts::run::failure_cause::{ProviderFailureOrigin, RunFailureCause};
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::test_registry::new_run_id;
use sidekicks_provider::run::state_entry::RunStateEntry;

use crate::run::routes::CodexRunBinding;
use crate::run::start::CODEX_TURN_START_TIMEOUT;
use crate::run::start::record::CodexTurnRequest;
use crate::run::turn_end_waiters::CodexTurnEndDeadline;
use crate::session::state::CodexTurnMessage;
use crate::session::test_fixture::messages::{turn_completed, turn_reply, turn_started};
use crate::session::test_fixture::{TEST_THREAD, TestCodexSession};

/// How long a test waits before it counts a hold on the session's task as a deadlock.
const DEADLOCK_BOUND: Duration = Duration::from_secs(10);

// An `error` frame of turn `turn-1` on [`TEST_THREAD`] on Codex's arm `kind`.
fn error_frame(kind: &str, will_retry: bool) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "error",
        "params": {
            "threadId": TEST_THREAD,
            "turnId": "turn-1",
            "willRetry": will_retry,
            "error": {"message": "The server is busy.", "codexErrorInfo": kind},
        },
    })
}

// The words OpenAI refuses a mistyped key with, quoting `key` where the key goes.
fn mistyped_key_words(key: &str) -> String {
    format!(
        "Incorrect API key provided: {key}. You can find your API key at \
         https://platform.openai.com/account/api-keys."
    )
}

// A key as OpenAI quotes it in that refusal: its prefix and last four characters around a mask.
fn quoted_key_fragment() -> String {
    format!("sk-proj-{}wxyz", "*".repeat(48))
}

// Codex's words reach the failed run's detail, which is stored and published, with the quoted key
// masked and nothing else changed, whether they came on the turn's end or on its last error frame.
// Kills: the mask skipped on the failed turn's error or on the error frame's, or words without a
// key changed.
#[rstest]
#[case::on_the_failed_turn(false, true)]
#[case::on_the_error_frame(true, true)]
#[case::with_no_key(false, false)]
#[tokio::test]
async fn a_failed_turns_detail_masks_the_key_codex_quotes(
    #[case] is_on_error_frame: bool,
    #[case] is_quoting_a_key: bool,
) {
    let (words, expected) = if is_quoting_a_key {
        (
            mistyped_key_words(&quoted_key_fragment()),
            mistyped_key_words("***"),
        )
    } else {
        (
            "The server is busy.".to_owned(),
            "The server is busy.".to_owned(),
        )
    };
    let mut session = TestCodexSession::start().await;
    let binding_id = session.record_binding().await;
    session.daemon_turn_bindings.open_on(binding_id);
    session.scripted.script.send(&turn_started("turn-1"));
    session.task.handle_next().await;
    let mut completed = turn_completed(TEST_THREAD, "turn-1", "failed");
    if is_on_error_frame {
        let mut error = error_frame("unauthorized", false);
        error["params"]["error"]["message"] = json!(words);
        session.scripted.script.send(&error);
        session.task.handle_next().await;
    } else {
        completed["params"]["turn"]["error"] = json!({"message": words});
    }

    session.scripted.script.send(&completed);
    session.task.handle_next().await;

    let details: Vec<Option<String>> = session
        .engine
        .run_moves()
        .into_iter()
        .filter_map(|change| {
            let RunStateEntry::Failed {
                provider_failure_detail,
                ..
            } = change.entry
            else {
                return None;
            };
            Some(provider_failure_detail.map(|detail| detail.as_str().to_owned()))
        })
        .collect();
    assert_eq!(details, [Some(expected)]);
}

// Kills: the failure sent before the cut, the cut left to the conversation's next turn or never
// sent, the cut sent before a turn other than the failed one, and the failure naming another
// message than the turn's opener or saying the cut did not land when it did.
#[tokio::test]
async fn a_turn_too_long_for_the_window_is_reverted_before_its_failure() {
    let mut session = TestCodexSession::start().await;
    let binding_id = session.record_binding().await;
    let run_id = new_run_id();
    session.task.run_routes.bind_run_delivery(
        run_id,
        CodexRunBinding {
            session_id: session.task.record.session_id,
            binding_id: binding_id.clone(),
            agent_id: session.daemon_turn_bindings.agent_id,
            step_bound: None,
        },
    );
    let opening = QueueItemId::try_from(mint_uuid_v7()).expect("a minted UUID is a queue item id");
    let run_start = Arc::clone(&session.run_start);
    let inbound = session.task.record.inbound.clone();
    let deadline = CodexTurnEndDeadline::new(CODEX_TURN_START_TIMEOUT);
    let start = run_start.start_turn(
        &inbound,
        run_id,
        binding_id,
        CodexTurnRequest {
            held_target: None,
            messages: vec![CodexTurnMessage {
                text: "Read every file.".to_owned(),
                skills: Vec::new(),
                attachments: Vec::new(),
            }],
            client_message_ids: vec![opening.to_string()],
            model: None,
            larger_window: None,
            effort: None,
            output_speed: None,
            output_speed_for_turn: None,
            output_schema: None,
            level: Some(PermissionLevel::Ask),
        },
        None,
        &deadline,
    );
    let engine = Arc::clone(&session.engine);
    let task = &mut session.task;
    let script = &mut session.scripted.script;
    let flow = async {
        task.handle_next().await;
        let sent = script.next_sent().await;
        assert_eq!(sent["method"], "turn/start");
        script.answer(&sent, &turn_reply("turn-9"));
        task.handle_next().await;
        script.send(&turn_started("turn-9"));
        task.handle_next().await;
        let mut completed = turn_completed(TEST_THREAD, "turn-9", "failed");
        completed["params"]["turn"]["error"] = json!({
            "message": "Codex ran out of room in the model's context window.",
            "codexErrorInfo": "contextWindowExceeded",
        });
        script.send(&completed);
        let service_side = async {
            let revert = script.next_sent().await;
            assert_eq!(revert["method"], "thread/revert");
            assert_eq!(revert["params"]["threadId"], TEST_THREAD);
            assert_eq!(revert["params"]["beforeTurnId"], "turn-9");
            assert!(
                !engine
                    .moves_of_run(run_id)
                    .iter()
                    .any(|entry| matches!(entry, RunStateEntry::Failed { .. })),
                "the run's failure waits for the revert's answer"
            );
            script.answer(&revert, &json!({}));
        };
        tokio::join!(task.handle_next(), service_side);
    };
    let (started, ()) = tokio::time::timeout(
        DEADLOCK_BOUND,
        Box::pin(async { tokio::join!(start, flow) }),
    )
    .await
    .expect("the turn starts, fails and is reverted");
    started.expect("the run's turn starts");

    let causes: Vec<Option<RunFailureCause>> = engine
        .moves_of_run(run_id)
        .into_iter()
        .filter_map(|entry| {
            let RunStateEntry::Failed { failure_cause, .. } = entry else {
                return None;
            };
            Some(failure_cause)
        })
        .collect();
    assert_eq!(
        causes,
        [Some(RunFailureCause::ContextWindowExceeded {
            origin: ProviderFailureOrigin::Value,
            returned_message_id: Some(
                FreeFormText::new(opening.to_string()).expect("a queue item id is a handle")
            ),
            cut_failure: None,
        })]
    );
}
