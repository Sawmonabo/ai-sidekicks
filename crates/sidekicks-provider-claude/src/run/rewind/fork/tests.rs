use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt;
use futures::future::BoxFuture;
use rstest::rstest;
use serde_json::{Value, json};
use sidekicks_platforms::{
    StandInAnswer, StandInHold, StandInProgram, read_recorded_arguments, write_stand_in_program,
};
use sidekicks_provider::driver::contract::params_and_results::DriverCliVersionReport;
use sidekicks_provider::driver::rewind::{RewindConversationResult, RewindTargetPresence};
use sidekicks_provider::port::bun_program::{BunProgram, BunUnavailable};
use sidekicks_provider::run::state_entry::RunStateEntry;
use tempfile::TempDir;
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
    FileGone,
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
    assert_eq!(
        read_claude_rewind_target(&session.live, TARGET_MESSAGE_ID)
            .await
            .expect("preflight"),
        RewindTargetPresence::BeforeCompaction
    );
    let programs = ready_fork(&session, 0).await;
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
    let waiting = programs.path().join("waiting");
    tokio::time::timeout(Duration::from_secs(10), async {
        while !waiting.exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the stand-in receives its arguments");
    let arguments = read_recorded_arguments(&programs.path().join("arguments"))
        .expect("the stand-in's arguments read");
    assert_eq!(arguments.last().expect("the title"), "The source title");
    let work = Path::new(&arguments[arguments.len() - 4]);
    let fork_file = format!("{FORK_ID}.jsonl");
    std::fs::write(work.join("projects/project").join(&fork_file), "{}\n")
        .expect("the stand-in writes its fork");
    std::fs::write(programs.path().join("release"), "").expect("the stand-in can answer");
    session.starts.wait_for_starts(1).await;
    assert!(!work.exists());
    assert!(project_folder.join(fork_file).is_file());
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
    assert!(arguments.contains(&session.live.provider_session_id));
    assert!(arguments.iter().any(|argument| argument == PARENT_ENTRY_ID));
    assert!(
        !arguments
            .iter()
            .any(|argument| argument == TARGET_MESSAGE_ID)
    );

    release.send(()).expect("the restart waits for its release");
    let result = rewind.await.expect("the undo's task ends");

    let started = session.starts.take_started();
    let restart = started.last().expect("the restart was started");
    assert_eq!(
        conversation_arguments(&restart.conversation),
        ["--resume", FORK_ID, "--session-began-as-copy", "1"]
    );
    let RewindConversationResult::Applied { fork: Some(fork) } = result else {
        panic!("expected the cut applied on the fork, got {result:?}");
    };
    assert_eq!(fork.resume_handle.as_str(), FORK_ID);
    check_restarted_titles(&session, restart, &recorded).await;
}

// The first name can precede init. The session sees only the genuine renames, in order after
// the new binding is recorded, even when Claude Code changes the spelling of a host rename.
async fn check_restarted_titles(
    session: &ScriptedSession,
    restart: &ScriptedStartRecord,
    recorded: &watch::Sender<bool>,
) {
    let report = |title: &str| {
        hand_scripted_frame(
            &*restart.listener,
            &session.start.routes,
            session.session_id,
            &json!({"type": "system", "subtype": "session_title_changed",
                    "session_id": FORK_ID, "title": title}),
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
    let file = project_folder_of(session).join(format!("{FORK_ID}.jsonl"));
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
    let programs = ready_fork(&session, 1).await;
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
    let arguments = read_recorded_arguments(&programs.path().join("arguments"))
        .expect("the stand-in's arguments read");
    assert_eq!(arguments.last().expect("an untitled source"), "");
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
        PreStopRefusal::FileGone => {}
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
        PreStopRefusal::FileGone
        | PreStopRefusal::TargetAbsent
        | PreStopRefusal::UsageLimitedFlaggingTarget
        | PreStopRefusal::NoAgreement => Some(ready_fork(&session, 0).await),
    };
    let answer = match refusal {
        PreStopRefusal::UsageLimitedFlaggingTarget => {
            json!({"rewound": false, "reason": "usage_limited", "target_not_found": true})
        }
        PreStopRefusal::FileGone
        | PreStopRefusal::TargetAbsent
        | PreStopRefusal::BunUnregistered
        | PreStopRefusal::BunUnavailable
        | PreStopRefusal::NoAgreement => json!({"rewound": false, "reason": "target_not_found"}),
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
        PreStopRefusal::UsageLimitedFlaggingTarget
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

// A stand-in bun that records the SDK arguments. On success the test writes the fork into
// the exact work folder bun received before allowing the stand-in to answer.
async fn ready_fork(session: &ScriptedSession, exit_code: u8) -> TempDir {
    let version_folder = session
        .data_folder
        .join("tools")
        .join("claude-agent-sdk")
        .join(CLAUDE_CODE_VERSION);
    std::fs::create_dir_all(&version_folder).expect("the SDK's version folder is made");
    std::fs::write(version_folder.join("sdk.mjs"), "").expect("the SDK's file is written");
    let programs = tempfile::tempdir().expect("the programs folder is made");
    let bun = write_stand_in_program(
        programs.path(),
        "bun",
        &StandInProgram {
            answers_by_argument: Vec::new(),
            otherwise: StandInAnswer {
                standard_output: json!({"sessionId": FORK_ID}).to_string(),
                exit_code,
                argument_record: Some(programs.path().join("arguments")),
                hold: (exit_code == 0).then(|| StandInHold {
                    waiting: programs.path().join("waiting"),
                    release: programs.path().join("release"),
                }),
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
        .sources
        .agent_sdk
        .note_installed_version(&report)
        .await;
    programs
}
