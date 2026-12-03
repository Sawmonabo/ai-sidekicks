use rstest::rstest;
use serde_json::{Value, json};

use crate::driver::codex::session::test_fixture::{
    TEST_THREAD, TestCodexSession, turn_completed, turn_started,
};
use crate::run::state_entry::RunStateEntry;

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
