use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::FutureExt;
use futures::future::BoxFuture;
use rstest::rstest;
use serde_json::{Value, json};
use sidekicks_platforms::{StandInAnswer, StandInProgram, write_stand_in_program};
use sidekicks_provider::driver::contract::params_and_results::DriverCliVersionReport;
use sidekicks_provider::driver::rewind::RewindConversationResult;
use sidekicks_provider::port::bun_program::{BunProgram, BunUnavailable};
use sidekicks_provider::run::state_entry::RunStateEntry;
use tempfile::TempDir;

use crate::run::rewind::tests::{
    TARGET_MESSAGE_ID, project_folder_of, script_cut_answers, spawn_agreed_rewind,
    write_conversation,
};
use crate::session::scripted::channel::{ScriptedChannel, ScriptedWrite};
use crate::session::scripted::{ScriptedSession, settle};
use crate::spawn::arguments::{ClaudeConversationStart, conversation_arguments};

// The fork's id the stand-in bun answers, in the form the SDK names a fork's file.
const FORK_ID: &str = "0f2d7f1e-3b5a-4c8e-9a6d-2e1b7c4d5f60";

// The Claude Code version the SDK's file is kept for.
const CLAUDE_CODE_VERSION: &str = "2.1.0";

// The entry before the person's message, which the fork keeps the conversation up to.
const PARENT_ENTRY_ID: &str = "reply-before-target";

// What refuses the fork before the stop in the refusal test.
#[derive(Clone, Copy, Debug)]
enum PreStopRefusal {
    // The conversation's file holds no entry for the message.
    TargetAbsent,
    // A usage limit that also flags the target missing.
    UsageLimitedFlaggingTarget,
    // The daemon's bun is not registered.
    BunUnregistered,
    // The daemon's bun is registered and its fetch was refused.
    BunUnavailable,
    // Claude Code refuses the cut for a missing target, and the person did not agree to restart.
    NoAgreement,
}

// The daemon's bun, a stand-in at `0`.
struct StandInBun(PathBuf);

impl BunProgram for StandInBun {
    fn bun_program(&self) -> BoxFuture<'_, Result<PathBuf, BunUnavailable>> {
        let bun = self.0.clone();
        async move { Ok(bun) }.boxed()
    }
}

// The daemon's bun whose fetch was refused.
struct RefusedBun;

impl BunProgram for RefusedBun {
    fn bun_program(&self) -> BoxFuture<'_, Result<PathBuf, BunUnavailable>> {
        async move {
            Err(BunUnavailable {
                refusal: "the fetch was refused".to_owned(),
            })
        }
        .boxed()
    }
}

// Killed by an `Applied` before the restarted process is up, by the old process's input closed, by
// the target itself forked through in place of its parent, by a restart with no copy mark, and by
// the lead run ended after the old process was stopped.
#[tokio::test]
async fn a_cut_before_the_last_compaction_answers_only_once_the_restart_on_the_fork_is_up() {
    let session = ScriptedSession::new().await;
    let lead = session.hold_lead_turn("lead");
    let project_folder = write_source_conversation(&session);
    let (_programs, bun_arguments) = ready_fork(&session, 0, &project_folder).await;
    script_cut_answers(
        &session,
        &[json!({"rewound": false, "reason": "target_not_found"})],
    );
    session
        .starts
        .script_session(Arc::new(ScriptedChannel::default()));
    let release = session.starts.hold_next_session_start();

    let rewind = spawn_agreed_rewind(&session, true);
    session.starts.wait_for_starts(1).await;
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
    let arguments = std::fs::read_to_string(&bun_arguments).expect("bun's arguments were kept");
    assert!(arguments.contains(&session.live.provider_session_id));
    assert!(arguments.contains(PARENT_ENTRY_ID));
    assert!(!arguments.contains(TARGET_MESSAGE_ID));

    release.send(()).expect("the restart waits for its release");
    let result = rewind.await.expect("the undo's task ends");

    let started = session.starts.take_started();
    let restart = &started
        .last()
        .expect("the restart was started")
        .conversation;
    assert_eq!(
        conversation_arguments(restart),
        ["--resume", FORK_ID, "--session-began-as-copy", "1"]
    );
    let RewindConversationResult::Applied {
        fork: Some(fork),
        cut_message_text: None,
    } = result
    else {
        panic!("expected the cut applied on the fork, got {result:?}");
    };
    assert_eq!(fork.resume_handle.as_str(), FORK_ID);
}

// Killed by no process left after the stop, by an `Applied`, and by a source relaunch with no
// cursor or row.
#[tokio::test]
async fn a_fork_that_fails_after_the_stop_resumes_the_source_conversation() {
    let session = ScriptedSession::new().await;
    let project_folder = write_source_conversation(&session);
    let (_programs, _bun_arguments) = ready_fork(&session, 1, &project_folder).await;
    script_cut_answers(
        &session,
        &[json!({"rewound": false, "reason": "target_not_found"})],
    );
    session
        .starts
        .script_session(Arc::new(ScriptedChannel::default()));

    let result = spawn_agreed_rewind(&session, true)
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
#[case::usage_limited_flagging_target(PreStopRefusal::UsageLimitedFlaggingTarget)]
#[case::bun_unregistered(PreStopRefusal::BunUnregistered)]
#[case::bun_unavailable(PreStopRefusal::BunUnavailable)]
#[case::no_agreement(PreStopRefusal::NoAgreement)]
#[tokio::test]
async fn a_fork_refused_before_the_stop_leaves_the_process_running(
    #[case] refusal: PreStopRefusal,
) {
    let session = ScriptedSession::new().await;
    let project_folder = project_folder_of(&session);
    match refusal {
        PreStopRefusal::TargetAbsent => write_conversation(
            &project_folder,
            &session.live.provider_session_id,
            &[user_entry("another-message", None)],
        ),
        PreStopRefusal::UsageLimitedFlaggingTarget
        | PreStopRefusal::BunUnregistered
        | PreStopRefusal::BunUnavailable
        | PreStopRefusal::NoAgreement => {
            write_source_conversation(&session);
        }
    }
    let _programs = match refusal {
        PreStopRefusal::BunUnregistered => None,
        PreStopRefusal::BunUnavailable => {
            assert!(
                session
                    .bun_program
                    .register(Arc::new(RefusedBun) as Arc<dyn BunProgram>)
                    .is_ok()
            );
            None
        }
        PreStopRefusal::TargetAbsent
        | PreStopRefusal::UsageLimitedFlaggingTarget
        | PreStopRefusal::NoAgreement => Some(ready_fork(&session, 0, &project_folder).await),
    };
    let answer = match refusal {
        PreStopRefusal::UsageLimitedFlaggingTarget => {
            json!({"rewound": false, "reason": "usage_limited", "target_not_found": true})
        }
        PreStopRefusal::TargetAbsent
        | PreStopRefusal::BunUnregistered
        | PreStopRefusal::BunUnavailable
        | PreStopRefusal::NoAgreement => json!({"rewound": false, "reason": "target_not_found"}),
    };
    script_cut_answers(&session, &[answer]);
    let is_restart_agreed = !matches!(refusal, PreStopRefusal::NoAgreement);

    let result = spawn_agreed_rewind(&session, is_restart_agreed)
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
        PreStopRefusal::TargetAbsent
        | PreStopRefusal::UsageLimitedFlaggingTarget
        | PreStopRefusal::BunUnregistered
        | PreStopRefusal::BunUnavailable => assert!(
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

// Readies the fork's every check: the SDK's file kept for the noted Claude Code version, and a
// stand-in bun registered that prints the fork's id and exits `exit_code`, its arguments written
// where the SDK would write the fork's file, so the fork placed beside its source holds them.
// Answers the stand-in's folder, kept alive by the caller, and the file beside the source.
async fn ready_fork(
    session: &ScriptedSession,
    exit_code: u8,
    project_folder: &Path,
) -> (TempDir, PathBuf) {
    let version_folder = session
        .data_folder
        .join("tools")
        .join("claude-agent-sdk")
        .join(CLAUDE_CODE_VERSION);
    std::fs::create_dir_all(&version_folder).expect("the SDK's version folder is made");
    std::fs::write(version_folder.join("sdk.mjs"), "").expect("the SDK's file is written");
    let fork_file = format!("{FORK_ID}.jsonl");
    let written_fork = session
        .data_folder
        .join("claude-forks")
        .join(session.session_id.to_string())
        .join("projects")
        .join("project")
        .join(&fork_file);
    let programs = tempfile::tempdir().expect("the programs folder is made");
    let bun = write_stand_in_program(
        programs.path(),
        "bun",
        &StandInProgram {
            answers_by_argument: Vec::new(),
            otherwise: StandInAnswer {
                standard_output: json!({"sessionId": FORK_ID}).to_string(),
                exit_code,
                argument_record: Some(written_fork),
                ..StandInAnswer::default()
            },
            first_call_wait: None,
        },
    )
    .expect("the stand-in bun is written");
    assert!(
        session
            .bun_program
            .register(Arc::new(StandInBun(bun)) as Arc<dyn BunProgram>)
            .is_ok()
    );
    let report = DriverCliVersionReport {
        raw_version: CLAUDE_CODE_VERSION.to_owned(),
        parsed_version: Some(CLAUDE_CODE_VERSION.to_owned()),
    };
    session
        .driver
        .agent_sdk
        .note_installed_version(&report)
        .await;
    (programs, project_folder.join(fork_file))
}
