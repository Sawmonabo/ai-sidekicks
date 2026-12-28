use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use rstest::rstest;
use serde_json::{Value, json};
use sidekicks_provider::driver::rewind::{RewindConversationResult, RewindTargetPresence};
use sidekicks_provider::run::state_entry::RunStateEntry;
use tokio::sync::watch;

use crate::run::rewind::read_claude_rewind_target;
use crate::run::rewind::tests::{
    TARGET_MESSAGE_ID, project_folder_of, script_cut_answers, spawn_agreed_rewind,
    write_conversation,
};
use crate::session::scripted::channel::{ScriptedChannel, ScriptedWrite};
use crate::session::scripted::daemon_services::PortCall;
use crate::session::scripted::starts::ScriptedStartRecord;
use crate::session::scripted::{ScriptedSession, hand_scripted_frame, settle};
use crate::spawn::arguments::{ClaudeConversationStart, conversation_arguments};

// The entry before the person's message, which the fork keeps the conversation up to.
const PARENT_ENTRY_ID: &str = "reply-before-target";

// What refuses the fork before the stop in the refusal test.
#[derive(Clone, Copy, Debug)]
enum PreStopRefusal {
    // The conversation's file holds no entry for the message.
    TargetAbsent,
    FileGone,
    // A usage limit that also flags the target missing.
    UsageLimitedFlaggingTarget,
    // Claude Code refuses the cut for a missing target, and the person did not agree to restart.
    NoAgreement,
}

// Killed by an `Applied` before the restarted process is up, by the old process's input closed, by
// the target itself forked through in place of its parent, by a restart with no copy mark, and by
// the lead run ended after the old process was stopped.
#[tokio::test]
async fn a_cut_before_the_last_compaction_answers_only_once_the_restart_on_the_fork_is_up() {
    let session = ScriptedSession::new().await;
    let lead = session.hold_lead_turn("lead");
    let project_folder = write_source_conversation(&session);
    assert_eq!(
        read_claude_rewind_target(&session.live, TARGET_MESSAGE_ID)
            .await
            .expect("preflight"),
        RewindTargetPresence::BeforeCompaction
    );
    script_cut_answers(
        &session,
        &[json!({"rewound": false, "reason": "target_not_found"})],
    );
    session
        .starts
        .script_session(Arc::new(ScriptedChannel::default()));
    let release = session.starts.hold_next_session_start();

    let (recorded, fence) = watch::channel(false);
    let rewind = spawn_agreed_rewind(&session, Some(fence));
    session.starts.wait_for_starts(1).await;
    let started = session.starts.take_started();
    let restart = started.last().expect("the restart was started");
    let ClaudeConversationStart::Resume {
        resume_handle: fork_id,
        ..
    } = &restart.conversation
    else {
        panic!("the fork restarts on a copy");
    };
    assert_ne!(fork_id, &session.live.provider_session_id);
    let copy = std::fs::read_to_string(project_folder.join(format!("{fork_id}.jsonl")))
        .expect("the fork is published beside its source");
    assert!(copy.contains("The source title"));
    settle().await;

    assert!(
        !rewind.is_finished(),
        "the cut answers only once the fork is up"
    );
    let writes = session.channel.writes();
    assert!(writes.contains(&ScriptedWrite::Terminate));
    assert!(!writes.contains(&ScriptedWrite::Close));
    // Ended before the stop, while the old stream was still there.
    assert_eq!(
        session.engine.moves_of_run(lead),
        [RunStateEntry::Interrupted {
            intended_close: None,
            trigger: None,
        }]
    );
    assert!(copy.contains(&session.live.provider_session_id));
    assert!(copy.contains(PARENT_ENTRY_ID));
    assert!(!copy.contains(TARGET_MESSAGE_ID));

    release.send(()).expect("the restart waits for its release");
    let result = rewind.await.expect("the undo's task ends");

    assert_eq!(
        conversation_arguments(&restart.conversation),
        ["--resume", fork_id.as_str(), "--session-began-as-copy", "1"]
    );
    let RewindConversationResult::Applied { fork: Some(fork) } = result else {
        panic!("expected the cut applied on the fork, got {result:?}");
    };
    assert_eq!(fork.resume_handle.as_str(), fork_id.as_str());
    check_restarted_titles(&session, restart, &recorded, fork_id).await;
}

// The first name can precede init. The session sees only the genuine renames, in order after
// the new binding is recorded, even when Claude Code changes the spelling of a host rename.
async fn check_restarted_titles(
    session: &ScriptedSession,
    restart: &ScriptedStartRecord,
    recorded: &watch::Sender<bool>,
    fork_id: &str,
) {
    let report = |title: &str| {
        hand_scripted_frame(
            &*restart.listener,
            &session.start.routes,
            session.session_id,
            &json!({"type": "system", "subtype": "session_title_changed",
                    "session_id": fork_id, "title": title}),
        );
    };
    let titles = || {
        session
            .ports
            .calls()
            .into_iter()
            .filter(|call| matches!(call, PortCall::SessionTitle(_)))
            .collect::<Vec<_>>()
    };
    let wait_for_titles = async |count| {
        tokio::time::timeout(Duration::from_secs(5), async {
            while titles().len() < count {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the provider rename reaches the session");
    };
    report("Source (fork)");
    report("Source (fork)");
    report("From terminal");
    settle().await;
    assert_eq!(titles(), []);
    recorded.send_replace(true);
    wait_for_titles(1).await;
    let file = project_folder_of(session).join(format!("{fork_id}.jsonl"));
    let save_title = |title: &str| {
        std::fs::write(
            &file,
            json!({"type": "custom-title", "customTitle": title}).to_string(),
        )
        .expect("Claude Code records its spelling before answering");
    };
    save_title("Mine (2)");
    session
        .driver
        .tell_session_name(session.session_id, " Mine ".to_owned(), false)
        .await
        .expect("the host renames the live conversation");
    report("Mine (2)");
    report("Mine (2)");
    report("Another title");
    wait_for_titles(2).await;
    save_title("Silent rename");
    session
        .driver
        .tell_session_name(session.session_id, "Silent rename".to_owned(), false)
        .await
        .expect("the host rename succeeds without a notification");
    report("New title");
    wait_for_titles(3).await;
    assert_eq!(
        titles(),
        [
            PortCall::SessionTitle("From terminal".to_owned()),
            PortCall::SessionTitle("Another title".to_owned()),
            PortCall::SessionTitle("New title".to_owned()),
        ]
    );
}

// Killed by no process left after the stop, by an `Applied`, and by a source relaunch with no
// cursor or row.
#[tokio::test]
async fn a_fork_that_fails_after_the_stop_resumes_the_source_conversation() {
    let session = ScriptedSession::new().await;
    let project_folder = project_folder_of(&session);
    write_conversation(
        &project_folder,
        &session.live.provider_session_id,
        &[
            user_entry("first-message", None),
            user_entry(TARGET_MESSAGE_ID, Some("first-message")),
        ],
    );
    session
        .starts
        .script_failed_session("the copy could not resume");
    script_cut_answers(
        &session,
        &[json!({"rewound": false, "reason": "target_not_found"})],
    );
    session
        .starts
        .script_session(Arc::new(ScriptedChannel::default()));

    let result = spawn_agreed_rewind(&session, Some(watch::channel(true).1))
        .await
        .expect("the undo's task ends");

    assert!(matches!(
        result,
        RewindConversationResult::Degraded {
            fallback_action: Some(_)
        }
    ));
    assert!(session.channel.writes().contains(&ScriptedWrite::Terminate));
    let started = session.starts.take_started();
    assert!(matches!(
        &started.last().expect("the source was resumed").conversation,
        ClaudeConversationStart::Resume {
            resume_handle,
            is_copy: false,
        } if *resume_handle == session.live.provider_session_id
    ));
    // Opened and recorded through the session directory, so it has its cursor and row.
    assert_eq!(session.relaunches.opened().len(), 1);
    assert_eq!(session.relaunches.reported(1).await.len(), 1);
}

// Killed by a stop before the checks, by a usage-limited refusal forked, and by a fork the person
// did not agree to.
#[rstest]
#[case::target_absent(PreStopRefusal::TargetAbsent)]
#[case::file_gone(PreStopRefusal::FileGone)]
#[case::usage_limited_flagging_target(PreStopRefusal::UsageLimitedFlaggingTarget)]
#[case::no_agreement(PreStopRefusal::NoAgreement)]
#[tokio::test]
async fn a_fork_refused_before_the_stop_leaves_the_process_running(
    #[case] refusal: PreStopRefusal,
) {
    let session = ScriptedSession::new().await;
    let project_folder = project_folder_of(&session);
    match refusal {
        PreStopRefusal::FileGone => {}
        PreStopRefusal::TargetAbsent => write_conversation(
            &project_folder,
            &session.live.provider_session_id,
            &[user_entry("another-message", None)],
        ),
        PreStopRefusal::UsageLimitedFlaggingTarget | PreStopRefusal::NoAgreement => {
            write_source_conversation(&session);
        }
    }
    let answer = match refusal {
        PreStopRefusal::UsageLimitedFlaggingTarget => {
            json!({"rewound": false, "reason": "usage_limited", "target_not_found": true})
        }
        PreStopRefusal::FileGone | PreStopRefusal::TargetAbsent | PreStopRefusal::NoAgreement => {
            json!({"rewound": false, "reason": "target_not_found"})
        }
    };
    script_cut_answers(&session, &[answer]);
    let restart = (!matches!(refusal, PreStopRefusal::NoAgreement)).then(|| watch::channel(true).1);

    let result = spawn_agreed_rewind(&session, restart)
        .await
        .expect("the undo's task ends");

    match refusal {
        PreStopRefusal::NoAgreement => assert_eq!(
            result,
            RewindConversationResult::TargetNotHeld {
                fallback_action: Some("rewind-refused: target_not_found".to_owned()),
                can_restart_at_message: true,
            }
        ),
        PreStopRefusal::TargetAbsent => assert_eq!(
            result,
            RewindConversationResult::MessageMissing("Claude Code no longer has this message")
        ),
        PreStopRefusal::FileGone => assert_eq!(
            result,
            RewindConversationResult::FileGone("Conversation file gone")
        ),
        PreStopRefusal::UsageLimitedFlaggingTarget => assert!(
            matches!(result, RewindConversationResult::Degraded { .. }),
            "{result:?}"
        ),
    }
    let writes = session.channel.writes();
    assert!(!writes.contains(&ScriptedWrite::Terminate));
    assert!(!writes.contains(&ScriptedWrite::Close));
    assert!(session.starts.take_started().is_empty());
}

// The live conversation's file: a message, the reply before the person's message, and that
// message; answers the project folder it is in.
fn write_source_conversation(session: &ScriptedSession) -> PathBuf {
    let project_folder = project_folder_of(session);
    write_conversation(
        &project_folder,
        &session.live.provider_session_id,
        &[
            user_entry("first-message", None),
            json!({
                "type": "assistant",
                "uuid": PARENT_ENTRY_ID,
                "parentUuid": "first-message",
                "message": {"role": "assistant", "content": "done"},
            }),
            user_entry(TARGET_MESSAGE_ID, Some(PARENT_ENTRY_ID)),
            json!({"type": "system", "subtype": "compact_boundary", "uuid": "compaction"}),
            json!({"type": "custom-title", "customTitle": "The source title"}),
        ],
    );
    project_folder
}

fn user_entry(uuid: &str, parent_uuid: Option<&str>) -> Value {
    json!({
        "type": "user",
        "uuid": uuid,
        "parentUuid": parent_uuid,
        "message": {"role": "user", "content": "go"},
    })
}
