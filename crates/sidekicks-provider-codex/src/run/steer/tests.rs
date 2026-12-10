//! What a turn's end does with the steers it still holds unechoed, and the place a steer keeps
//! among them when its send fails.

use serde_json::{Value, json};
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::test_registry::{new_message_id, new_run_id};

use super::{steer_codex_run, take_blocked_codex_steers};
use crate::delivery::frames::CodexTurnEnding;
use crate::session::state::CodexSteerContent;
use crate::session::test_fixture::{TEST_THREAD, TestCodexSession};

// Paused time, so the first steer's request runs out its deadline at once. A steer whose answer
// never came may have been taken and its prompt hook run, so it keeps its place, and the next
// steer's refusal pairs with its own prompt. Two helper move notes and a declined approval's words
// the hook then blocks come back with their hook's words, or none where it gave none, and never as
// a queue refusal. Killed by taking a steer back on every failure (the second steer would pair
// with the first's prompt, which passed), by a note's or a decline's refusal dropped or listed as
// a message's, and by words of ours given to a note whose hook gave none.
#[tokio::test(start_paused = true)]
async fn a_steer_whose_answer_never_came_keeps_its_place_among_the_turns_steers() {
    let mut session = TestCodexSession::start().await;
    let run_id = new_run_id();
    let (unanswered, blocked) = (new_message_id(), new_message_id());
    session
        .task
        .record
        .add_active_turn("turn-1".to_owned(), run_id);
    let inbound = session.task.record.inbound.clone();
    let script = &mut session.scripted.script;

    let first = steer_codex_run(
        &inbound,
        run_id,
        None,
        unanswered,
        CodexSteerContent::Message,
        async { Ok(Vec::new()) },
    );
    let (first, ()) = session
        .task
        .drive(async {
            tokio::join!(first, async {
                let sent = script.next_sent().await;
                assert_eq!(sent["method"], "turn/steer");
            })
        })
        .await;
    let second = steer_codex_run(
        &inbound,
        run_id,
        None,
        blocked,
        CodexSteerContent::Message,
        async { Ok(Vec::new()) },
    );
    let (second, ()) = session
        .task
        .drive(async {
            tokio::join!(second, async {
                let sent = script.next_sent().await;
                assert_eq!(sent["method"], "turn/steer");
                script.answer(&sent, &json!({"turnId": "turn-1"}));
            })
        })
        .await;
    for content in [
        CodexSteerContent::HelperMoveNote,
        CodexSteerContent::HelperMoveNote,
        CodexSteerContent::DeclineFollowUp,
    ] {
        let steered = steer_codex_run(&inbound, run_id, None, new_message_id(), content, async {
            Ok(Vec::new())
        });
        let (steered, ()) = session
            .task
            .drive(async {
                tokio::join!(steered, async {
                    let sent = script.next_sent().await;
                    script.answer(&sent, &json!({"turnId": "turn-1"}));
                })
            })
            .await;
        assert!(steered.is_ok(), "Codex took the {content:?}");
    }
    // The opening prompt and the unanswered steer pass the hook; the second steer, both notes and
    // the decline's words are blocked, the second note with no words.
    for (status, words) in [
        ("completed", ""),
        ("completed", ""),
        ("blocked", "keys stay home"),
        ("blocked", "notes stay out"),
        ("blocked", ""),
        ("blocked", "reasons stay out"),
    ] {
        script.send(&prompt_hook_completed(status, words));
        session.task.handle_next().await;
    }
    let steers =
        take_blocked_codex_steers(&mut session.task.record, "turn-1", CodexTurnEnding::Live);

    assert!(
        matches!(first, Err(DriverError::Unanswered(_))),
        "no answer came for the first steer"
    );
    assert!(second.is_ok(), "Codex took the second steer");
    let refused: Vec<(QueueItemId, Option<String>)> = steers
        .refused
        .into_iter()
        .map(|(message_id, words)| (message_id, words.map(FreeFormText::into_string)))
        .collect();
    assert_eq!(refused, [(blocked, Some("keys stay home".to_owned()))]);
    let blocked_steered_words: Vec<Option<String>> = steers
        .blocked_steered_words
        .into_iter()
        .map(|words| words.map(|words| words.as_str().to_owned()))
        .collect();
    assert_eq!(
        blocked_steered_words,
        [
            Some("notes stay out".to_owned()),
            None,
            Some("reasons stay out".to_owned())
        ]
    );
}

// One run of the person's one `userPromptSubmit` hook handler on a prompt of `turn-1`, ending
// `status` with `words`.
fn prompt_hook_completed(status: &str, words: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "hook/completed",
        "params": {
            "threadId": TEST_THREAD,
            "turnId": "turn-1",
            "run": {
                "id": "user-prompt-submit:0:/hooks.json",
                "eventName": "userPromptSubmit",
                "status": status,
                "entries": if words.is_empty() { json!([]) } else { json!([{"text": words}]) },
            },
        },
    })
}
