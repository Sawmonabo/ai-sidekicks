use std::path::{Path, PathBuf};
use std::sync::Arc;

use rstest::rstest;
use serde_json::{Value, json};
use sidekicks_contracts::run::failure_cause::{ProviderFailureOrigin, RunFailureCause};
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_platforms::PathRules;
use sidekicks_provider::driver::rewind::{RewindConversationParams, RewindConversationResult};
use sidekicks_provider::run::state_entry::RunStateEntry;
use sidekicks_provider::run::turn_end::TurnOutcome;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::port_registration::PortRegistration;

use super::ClaudeConversationCuts;
use super::fork::ClaudeForkRestart;
use crate::session::scripted::channel::ScriptedAnswer;
use crate::session::scripted::held_calls::init;
use crate::session::scripted::{SCRIPTED_PROVIDER_SESSION_ID, ScriptedSession, binding_id, settle};
use crate::spawn::environment::claude_config_folder;

// The person's message every test cuts back to.
pub(super) const TARGET_MESSAGE_ID: &str = "target-message";

// Which of a merged command's three members the undo goes back to.
#[derive(Clone, Copy, Debug)]
enum MergedMember {
    Middle,
    // The member whose uuid the command's entry carries.
    Last,
}

// What the live conversation's file holds for the target in the forked-target test.
#[derive(Clone, Copy, Debug)]
enum LiveConversation {
    // A fork of the source conversation, its copy of the target `forked-target`.
    Fork,
    // A fork of the source conversation, whose command `u-3` held the target with `u-1` before
    // `u-3`'s own message; the fork's copy of the command is `forked-command`.
    ForkOfMergedCommand,
    // The target's own entry, under its own id.
    Own,
}

// How the undo's cut settles in the run-end test.
#[derive(Clone, Copy, Debug)]
enum CutSettling {
    // Applied, after Claude Code sent the interrupted turn's `result` ahead of the answer.
    AppliedAfterResult,
    // Refused for good.
    Refused,
}

// Killed by sending no second cut, by sending it before the turn settles, and by sending it with
// another target.
#[tokio::test(start_paused = true)]
async fn a_refusal_claude_code_marks_sendable_is_sent_once_more_after_the_turn_settles() {
    let session = ScriptedSession::new().await;
    session.hold_lead_turn("lead");
    script_cut_answers(
        &session,
        &[
            json!({"rewound": false, "reason": "turn_running"}),
            json!({"rewound": true}),
        ],
    );

    let rewind = spawn_rewind(&session);
    settle().await;
    assert_eq!(cut_requests(&session).len(), 1);

    session
        .start
        .routes
        .settle_turn_holds(session.session_id, None);
    let result = rewind.await.expect("the undo's task ends");

    let targets: Vec<Value> = cut_requests(&session)
        .into_iter()
        .map(|request| request["target_message_uuid"].clone())
        .collect();
    assert_eq!(
        targets,
        [json!(TARGET_MESSAGE_ID), json!(TARGET_MESSAGE_ID)]
    );
    assert_eq!(
        result,
        RewindConversationResult::Applied {
            fork: None,
            cut_message_text: None,
        }
    );
}

// Killed by sending again a refusal Claude Code marks final, by a third send, and by sending again
// a word outside the set.
#[rstest]
#[case::final_code(
    &[json!({"rewound": false, "reason": "stale_target"})],
    1,
    "stale_target"
)]
#[case::second_refusal(
    &[
        json!({"rewound": false, "reason": "turn_running"}),
        json!({"rewound": false, "reason": "turn_running"}),
    ],
    2,
    "turn_running"
)]
#[tokio::test(start_paused = true)]
async fn a_final_refusal_or_a_second_one_is_never_sent_again(
    #[case] answers: &[Value],
    #[case] sends: usize,
    #[case] reason: &str,
) {
    let session = ScriptedSession::new().await;
    script_cut_answers(&session, answers);
    // A third send would be answered as applied.
    script_cut_answers(&session, &[json!({"rewound": true})]);

    let result = spawn_rewind(&session).await.expect("the undo's task ends");

    assert_eq!(cut_requests(&session).len(), sends);
    assert_eq!(
        result,
        RewindConversationResult::Degraded {
            fallback_action: Some(format!("rewind-refused: {reason}")),
        }
    );
}

// Claude Code's conversation file holds the three messages as one command, `user` entry `u-3`, and
// finds no entry for the earlier two. The middle member's undo is cut once more
// before the command; the last member's lands on its first send. Killed by no second send, by a
// second send under any id but the command entry's own or by reading a summary as a command.
#[rstest]
#[case::middle(MergedMember::Middle)]
#[case::last(MergedMember::Last)]
#[tokio::test(start_paused = true)]
async fn an_undo_to_a_merged_message_is_cut_before_its_command_from_any_member(
    #[case] member: MergedMember,
) {
    let session = ScriptedSession::new().await;
    let project_folder = project_folder_of(&session);
    let (command_uuid, earlier_members) = match member {
        MergedMember::Middle => ("u-3", ["u-1", TARGET_MESSAGE_ID]),
        MergedMember::Last => (TARGET_MESSAGE_ID, ["u-1", "u-2"]),
    };
    write_conversation(
        &project_folder,
        &session.live.provider_session_id,
        &[
            // A summary naming the target first, which no `user` entry is.
            json!({"type": "system", "uuid": "s-1", "mergedSendUuids": [TARGET_MESSAGE_ID]}),
            json!({
                "type": "user",
                "uuid": command_uuid,
                "mergedSendUuids": earlier_members,
                "message": {"role": "user", "content": "one\ntwo\nthree"},
            }),
        ],
    );
    let applied = json!({"rewound": true, "prefillText": "one\ntwo\nthree"});
    let missing = json!({"rewound": false, "reason": "target_not_found"});
    match member {
        MergedMember::Middle => {
            script_cut_answers(&session, &[missing, applied]);
        }
        MergedMember::Last => script_cut_answers(&session, &[applied]),
    }

    let result = spawn_rewind(&session).await.expect("the undo's task ends");

    let targets: Vec<Value> = cut_requests(&session)
        .into_iter()
        .map(|request| request["target_message_uuid"].clone())
        .collect();
    let applied_result = RewindConversationResult::Applied {
        fork: None,
        cut_message_text: Some("one\ntwo\nthree".to_owned()),
    };
    match member {
        MergedMember::Middle => {
            assert_eq!(targets, [json!(TARGET_MESSAGE_ID), json!("u-3")]);
            assert_eq!(result, applied_result);
        }
        MergedMember::Last => {
            assert_eq!(targets, [json!(TARGET_MESSAGE_ID)]);
            assert_eq!(result, applied_result);
        }
    }
}

// The live conversation was forked from `source-session` after the target, so Claude Code finds
// the target missing and holds it only under the fork's own copy; in the `Own` case it is no fork
// and holds the target under its own id. Killed by no mapping, by the flag ignored, by the mapped
// send under the old id, by a third send, by a mapping to itself, by the mapping skipped after the
// sendable resend, and by the merged command not looked for once the fork's trace finds no copy.
#[rstest]
#[case::mapped(
    &[json!({"rewound": false, "reason": "target_not_found"}), json!({"rewound": true})],
    LiveConversation::Fork,
    &[TARGET_MESSAGE_ID, "forked-target"],
    None
)]
#[case::mapped_after_the_sendable_resend(
    &[
        json!({"rewound": false, "reason": "turn_running"}),
        json!({"rewound": false, "reason": "target_not_found"}),
        json!({"rewound": true}),
    ],
    LiveConversation::Fork,
    &[TARGET_MESSAGE_ID, TARGET_MESSAGE_ID, "forked-target"],
    None
)]
#[case::flagged_missing(
    &[json!({"rewound": false, "target_not_found": true}), json!({"rewound": true})],
    LiveConversation::Fork,
    &[TARGET_MESSAGE_ID, "forked-target"],
    None
)]
#[case::mapped_and_refused_again(
    &[
        json!({"rewound": false, "reason": "target_not_found"}),
        json!({"rewound": false, "reason": "target_not_found"}),
    ],
    LiveConversation::Fork,
    &[TARGET_MESSAGE_ID, "forked-target"],
    Some("target_not_found")
)]
#[case::maps_to_itself(
    &[json!({"rewound": false, "reason": "target_not_found"})],
    LiveConversation::Own,
    &[TARGET_MESSAGE_ID],
    Some("target_not_found")
)]
#[case::forked_merged_member(
    &[json!({"rewound": false, "reason": "target_not_found"}), json!({"rewound": true})],
    LiveConversation::ForkOfMergedCommand,
    &[TARGET_MESSAGE_ID, "forked-command"],
    None
)]
#[tokio::test(start_paused = true)]
async fn a_missing_target_is_sent_once_more_under_the_forks_own_id(
    #[case] answers: &[Value],
    #[case] conversation: LiveConversation,
    #[case] targets: &[&str],
    #[case] refusal_reason: Option<&str>,
) {
    let session = ScriptedSession::new().await;
    let project_folder = project_folder_of(&session);
    let message = |uuid: &str| {
        json!({
            "type": "user",
            "uuid": uuid,
            "message": {"role": "user", "content": "go"},
        })
    };
    let merged_command = |uuid: &str| {
        json!({
            "type": "user",
            "uuid": uuid,
            "mergedSendUuids": ["u-1", TARGET_MESSAGE_ID],
            "message": {"role": "user", "content": "one\ntwo\nthree"},
        })
    };
    // Each copy keeps its source's members, as a fork writes it, under the fork's own uuid.
    let forked = |mut entry: Value, uuid: &str, source_uuid: &str| {
        entry["uuid"] = json!(uuid);
        entry["forkedFrom"] = json!({"sessionId": "source-session", "messageUuid": source_uuid});
        entry
    };
    let (source, live) = match conversation {
        LiveConversation::Fork => (
            Some(message(TARGET_MESSAGE_ID)),
            forked(
                message(TARGET_MESSAGE_ID),
                "forked-target",
                TARGET_MESSAGE_ID,
            ),
        ),
        LiveConversation::ForkOfMergedCommand => (
            Some(merged_command("u-3")),
            forked(merged_command("u-3"), "forked-command", "u-3"),
        ),
        LiveConversation::Own => (None, message(TARGET_MESSAGE_ID)),
    };
    if let Some(source) = source {
        write_conversation(&project_folder, "source-session", &[source]);
    }
    write_conversation(&project_folder, &session.live.provider_session_id, &[live]);
    script_cut_answers(&session, answers);
    // A further send would be answered as applied.
    script_cut_answers(&session, &[json!({"rewound": true})]);

    let result = spawn_rewind(&session).await.expect("the undo's task ends");

    let sent: Vec<Value> = cut_requests(&session)
        .into_iter()
        .map(|request| request["target_message_uuid"].clone())
        .collect();
    let expected: Vec<Value> = targets.iter().map(|target| json!(target)).collect();
    assert_eq!(sent, expected);
    assert_eq!(
        result,
        match refusal_reason {
            None => RewindConversationResult::Applied {
                fork: None,
                cut_message_text: None,
            },
            Some(reason) => RewindConversationResult::TargetNotHeld {
                fallback_action: Some(format!("rewind-refused: {reason}")),
                can_restart_at_message: true,
            },
        }
    );
}

// Killed by ending the lead run through the superseded run's `Failed` end, by dropping the end's
// dispatch rather than awaiting it, by writing no turn end, by leaving the ended turn open on the
// stream, by delivering a held `result` as a second end, by losing the number of a turn whose
// `result` came first, and by leaving the hold unreleased on a refusal.
#[rstest]
#[case::applied_after_result(CutSettling::AppliedAfterResult)]
#[case::refused(CutSettling::Refused)]
#[tokio::test(start_paused = true)]
async fn an_undo_cut_settles_the_lead_runs_end_as_its_answer_says(#[case] settling: CutSettling) {
    let session = ScriptedSession::new().await;
    let lead = session.hold_lead_turn("lead");
    session.frame(&init());
    settle().await;
    let open_turn_number = session
        .stream
        .open_turn()
        .0
        .and_then(|turn| turn.turn_number)
        .expect("the lead's turn is open and numbered");
    let result = json!({
        "type": "result",
        "subtype": "success",
        "is_error": false,
        "result": "done",
        "session_id": SCRIPTED_PROVIDER_SESSION_ID,
    });
    let answer = match settling {
        CutSettling::AppliedAfterResult => json!({"rewound": true}),
        CutSettling::Refused => json!({"rewound": false, "reason": "stale_target"}),
    };
    script_cut_answers(&session, &[answer]);
    let release_answer = session.channel.hold_next_control("rewind_conversation");

    let rewind = spawn_rewind(&session);
    settle().await;
    if matches!(settling, CutSettling::AppliedAfterResult) {
        session.frame(&result);
        settle().await;
        assert_eq!(session.engine.moves_of_run(lead), []);
    }
    release_answer.send(()).unwrap_or(());
    rewind.await.expect("the undo's task ends");

    if matches!(settling, CutSettling::Refused) {
        session.frame(&result);
        settle().await;
        assert_eq!(
            session.engine.moves_of_run(lead),
            [RunStateEntry::Completed {
                intended_close: None
            }]
        );
        assert_eq!(session.engine.daemon_interrupt_ends_of_run(lead), [false]);
        return;
    }
    // Read at the undo's return, with nothing settled after it.
    assert_eq!(
        session.engine.moves_of_run(lead),
        [RunStateEntry::Interrupted {
            intended_close: None,
            trigger: None,
        }]
    );
    assert_eq!(session.engine.daemon_interrupt_ends_of_run(lead), [true]);
    let ended_turns: Vec<_> = session
        .engine
        .deliveries()
        .into_iter()
        .filter(|delivery| delivery.kind == "runLifecycle")
        .map(|delivery| (delivery.turn_end, delivery.ended_turn_number))
        .collect();
    assert_eq!(
        ended_turns,
        [(Some(TurnOutcome::Interrupted(None)), Some(open_turn_number))]
    );
    assert_eq!(session.stream.open_turn().0, None);

    session.frame(&result);
    settle().await;
    assert_eq!(session.engine.moves_of_run(lead).len(), 1);
}

// Claude Code's own order, as probed: the too-long `result` naming A, then the steer B it starts a
// turn of its own for, stopped by the cut. Killed by delivering the failure before the cut answers
// or twice, by naming another target or last-seen message, by a cut that stops no running turn, by
// a failure naming no message or saying the cut did not land, and by opening a turn for the steer.
#[tokio::test(start_paused = true)]
async fn a_turn_too_long_for_the_window_is_cut_at_its_message_before_its_failure() {
    let session = ScriptedSession::new().await;
    let lead = session.hold_lead_turn("lead");
    let (message, steer) = (mint_uuid_v7().to_string(), mint_uuid_v7().to_string());
    lock(&session.start.prompts).record_written(session.session_id, lead, &message, false);
    session.frame(&command_lifecycle(&message, "started"));
    session.frame(&init());
    settle().await;
    let open_turn_number = session
        .stream
        .open_turn()
        .0
        .and_then(|turn| turn.turn_number)
        .expect("the lead's turn is open and numbered");
    lock(&session.start.prompts).record_written(session.session_id, lead, &steer, true);
    let removed = [message.clone(), steer.clone()];
    script_cut_answers(
        &session,
        &[json!({"rewound": true, "removedUserMessageUuids": removed})],
    );
    let release_answer = session.channel.hold_next_control("rewind_conversation");

    session.frame(&json!({
        "type": "result",
        "subtype": "success",
        "is_error": true,
        "terminal_reason": "prompt_too_long",
        "result": "Prompt is too long",
        "user_message_uuid": message,
        "session_id": SCRIPTED_PROVIDER_SESSION_ID,
    }));
    session.frame(&command_lifecycle(&message, "cancelled"));
    session.frame(&command_lifecycle(&steer, "started"));
    session.frame(&init());
    session.frame(&json!({
        "type": "result",
        "subtype": "error_during_execution",
        "is_error": true,
        "terminal_reason": "aborted_streaming",
        "user_message_uuid": steer,
        "session_id": SCRIPTED_PROVIDER_SESSION_ID,
    }));
    session.frame(&command_lifecycle(&steer, "cancelled"));
    settle().await;

    let cuts: Vec<Value> = cut_requests(&session)
        .into_iter()
        .map(|request| {
            json!([
                request["target_message_uuid"],
                request["last_seen_user_message_uuid"],
                request["interrupt_if_running"],
            ])
        })
        .collect();
    assert_eq!(cuts, [json!([message, steer, true])]);
    assert_eq!(session.engine.moves_of_run(lead), []);
    release_answer.send(()).unwrap_or(());
    settle().await;

    let expected = RunFailureCause::ContextWindowExceeded {
        origin: ProviderFailureOrigin::Value,
        returned_message_id: Some(FreeFormText::new(message.clone()).expect("a uuid fits")),
        conversation_failure: None,
    };
    let moves = session.engine.moves_of_run(lead);
    assert!(
        matches!(
            moves.as_slice(),
            [RunStateEntry::Failed { failure_cause: Some(cause), .. }] if *cause == expected
        ),
        "{moves:?}"
    );
    let steered: Vec<_> = session
        .engine
        .deliveries()
        .into_iter()
        .filter(|delivery| delivery.kind == "turnSteered")
        .map(|delivery| delivery.steered_turn_number)
        .collect();
    assert_eq!(steered, [Some(open_turn_number)]);
    assert_eq!(session.engine.first_daemon_turn_run(), None);
}

// Claude Code's report that the command `command_uuid` reached `state`.
fn command_lifecycle(command_uuid: &str, state: &str) -> Value {
    json!({
        "type": "command_lifecycle",
        "session_id": SCRIPTED_PROVIDER_SESSION_ID,
        "command_uuid": command_uuid,
        "state": state,
    })
}

// The project folder the scripted session's conversation files are written in, made. Asserts
// first that the session's config folder lies in the fixture's own folder, so no read reaches
// the person's own `~/.claude`.
pub(super) fn project_folder_of(session: &ScriptedSession) -> PathBuf {
    let config_folder = claude_config_folder(
        &session.live.spawn_bound_legs.spawn_environment,
        PathRules::NATIVE,
    )
    .expect("the scripted session's home is known");
    let fixture_folder = session.home.parent().expect("the home sits in a folder");
    assert!(
        config_folder.starts_with(fixture_folder),
        "{config_folder:?}"
    );
    let project_folder = config_folder.join("projects").join("-work");
    std::fs::create_dir_all(&project_folder).expect("the project folder is made");
    project_folder
}

// Writes conversation `conversation_id`'s file into `project_folder`, one entry a line, each line
// ended, as Claude Code writes them.
pub(super) fn write_conversation(project_folder: &Path, conversation_id: &str, entries: &[Value]) {
    let mut lines = String::new();
    for entry in entries {
        lines.push_str(&entry.to_string());
        lines.push('\n');
    }
    std::fs::write(
        project_folder.join(format!("{conversation_id}.jsonl")),
        lines,
    )
    .expect("the conversation file is written");
}

// The cuts over the scripted session's own routes, prompts, dialogs, streams and context reads.
fn cuts_of(session: &ScriptedSession) -> Arc<ClaudeConversationCuts> {
    Arc::new(ClaudeConversationCuts {
        routes: Arc::clone(&session.start.routes),
        prompts: Arc::clone(&session.start.prompts),
        dialogs: Arc::clone(&session.parts.run_controls.dialogs),
        streams: Arc::clone(&session.start.streams),
        context_readings: Arc::clone(&session.parts.establishment.task_services.context_readings),
        reviewer_denials: Arc::new(PortRegistration::new("reviewer denials")),
    })
}

// Scripts the answers of the session's next cuts, in order.
pub(super) fn script_cut_answers(session: &ScriptedSession, answers: &[Value]) {
    for answer in answers {
        session
            .channel
            .answer("rewind_conversation", ScriptedAnswer::Reply(answer.clone()));
    }
}

// The cuts written so far, in order.
pub(super) fn cut_requests(session: &ScriptedSession) -> Vec<Value> {
    session
        .channel
        .control_requests()
        .into_iter()
        .filter(|request| request["subtype"] == "rewind_conversation")
        .collect()
}

// Runs the person's undo back to the target off the test's task, with no approvals registered
// and no agreement to restart.
fn spawn_rewind(session: &ScriptedSession) -> tokio::task::JoinHandle<RewindConversationResult> {
    spawn_agreed_rewind(session, false)
}

// Runs the person's undo back to the target off the test's task, with no approvals registered,
// the person's agreement to restart Claude Code at the message as `is_restart_agreed` says.
pub(super) fn spawn_agreed_rewind(
    session: &ScriptedSession,
    is_restart_agreed: bool,
) -> tokio::task::JoinHandle<RewindConversationResult> {
    let cuts = cuts_of(session);
    let live = Arc::clone(&session.live);
    let (driver, parts) = (Arc::clone(&session.driver), Arc::clone(&session.parts));
    let params = RewindConversationParams {
        session_id: session.session_id,
        // The driver reads the session's live process, never this id.
        binding_id: binding_id("lead"),
        target_message_id: TARGET_MESSAGE_ID.to_owned(),
        target_turn_opener_id: None,
        target_turn_id: None,
        is_restart_agreed,
    };
    tokio::spawn(async move {
        let restart = ClaudeForkRestart {
            restarts: &parts.restarts,
            agent_sdk: &driver.agent_sdk,
            spawner: &driver.sources.spawner,
        };
        cuts.rewind(&live, &params, restart)
            .await
            .expect("the cut is answered")
    })
}
