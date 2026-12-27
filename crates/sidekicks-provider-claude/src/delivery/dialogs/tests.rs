use std::sync::{Arc, Mutex};

use futures::FutureExt;
use rstest::rstest;
use serde_json::value::RawValue;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::provider_choice::RunUsageCreditsChoice;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_provider::driver::run_control::{
    AnswerProviderChoiceParams, AnswerProviderChoiceResult, ProviderChoiceAnswer,
};
use sidekicks_provider::run::delivery::{InboundDelivery, InboundOutcome, UnstampedRow};
use sidekicks_provider::runtime_binding::test_store::test_provider_account_id;

use super::{ClaudeDialogSession, ClaudeProviderDialogs, MockClaudeDialogPorts};
use crate::run::routes::ClaudeBoundRun;
use crate::session::transport::channel::MockClaudeProcessChannel;
use crate::session::transport::inbound::{
    ClaudeControlAnswer, ClaudeInboundRequestId, ClaudeUserDialog,
};
use crate::session::transport::user_message::{ClaudeWriteAttempt, ClaudeWriteDelivery};

const REFUSAL: (&str, &str) = (
    "refusal_fallback_prompt",
    r#"{"originalModel":"claude-fable-5","fallbackModel":"claude-opus-5"}"#,
);
const USAGE_CREDITS: (&str, &str) = (
    "fable_overage_consent_prompt",
    r#"{"overagesEnabled":true}"#,
);

// Kills: a dialog sent again, before or after its answer, showing a second row and a second move
// (the seen ids removed), and an answer sent in the contract's spelling instead of Claude Code's.
#[rstest]
#[case::consent(
    USAGE_CREDITS,
    ProviderChoiceAnswer::UsageCredits { choice: RunUsageCreditsChoice::Consent },
    "consent",
    "creditsRequested"
)]
#[tokio::test]
async fn a_dialog_sent_again_shows_once_and_its_answer_goes_in_claude_codes_words(
    #[case] (kind, payload): (&str, &str),
    #[case] answer: ProviderChoiceAnswer,
    #[case] word: &str,
    #[case] requested: &str,
) {
    let (delivered, ends) = (Delivered::default(), Delivered::default());
    let dialogs = dialogs(&delivered, &ends);
    let written = Arc::new(Mutex::new(Vec::new()));
    let channel = writing_channel(&written);
    let session = session(&channel);
    let run = bound_run();
    let asked = dialog(kind, payload);

    for _ in 0..2 {
        dialogs
            .take_dialog(
                &session,
                ClaudeInboundRequestId::new("dialog-1".to_owned()),
                &asked,
                run.clone(),
            )
            .await;
    }
    let answered = dialogs
        .answer(&session, &answer_params(&session, &run, answer))
        .await
        .expect("the answer is written");
    // Replayed after the answer let the choice go, as a re-sent `initialize` replays it.
    dialogs
        .take_dialog(
            &session,
            ClaudeInboundRequestId::new("dialog-1".to_owned()),
            &asked,
            run.clone(),
        )
        .await;

    assert_eq!(taken(&delivered), [requested, "WaitingForInput"]);
    assert_eq!(answered, AnswerProviderChoiceResult::Answered {});
    assert_eq!(
        *written.lock().expect("the sink is never poisoned"),
        [(
            "dialog-1".to_owned(),
            format!(r#"{{"behavior":"completed","result":"{word}"}}"#)
        )]
    );
}

// Kills: an answer cut mid-write written again once the check shows Claude Code took it, or not
// written again while the check still lists its id.
#[rstest]
#[case::taken(&[], 1)]
#[case::still_pending(&["dialog-1"], 2)]
#[tokio::test]
async fn an_answer_cut_mid_write_is_written_again_only_while_its_id_is_pending(
    #[case] pending: &'static [&'static str],
    #[case] writes: usize,
) {
    let (delivered, ends) = (Delivered::default(), Delivered::default());
    let dialogs = dialogs(&delivered, &ends);
    let mut channel = MockClaudeProcessChannel::new();
    let mut attempts = 0;
    channel
        .expect_answer_inbound_request()
        .times(writes)
        .returning(move |_, _| {
            attempts += 1;
            let first = attempts == 1;
            async move {
                if first {
                    ClaudeWriteAttempt::Failed {
                        delivery: ClaudeWriteDelivery::Indeterminate,
                        cause: std::io::Error::other("the pipe broke mid-line"),
                    }
                } else {
                    ClaudeWriteAttempt::Written
                }
            }
            .boxed()
        });
    channel
        .expect_send_control_request()
        .times(1)
        .returning(move |_| {
            async move {
                Ok(ClaudeControlAnswer {
                    permission_reports: None,
                    response: None,
                    pending_user_dialog_requests: Some(
                        pending.iter().map(|&id| id.to_owned()).collect(),
                    ),
                })
            }
            .boxed()
        });
    let session = session(&channel);
    let run = bound_run();
    let (kind, payload) = USAGE_CREDITS;
    dialogs
        .take_dialog(
            &session,
            ClaudeInboundRequestId::new("dialog-1".to_owned()),
            &dialog(kind, payload),
            run.clone(),
        )
        .await;

    let answered = dialogs
        .answer(
            &session,
            &answer_params(
                &session,
                &run,
                ProviderChoiceAnswer::UsageCredits {
                    choice: RunUsageCreditsChoice::Consent,
                },
            ),
        )
        .await;

    assert_eq!(
        answered.expect("the check settled the answer"),
        AnswerProviderChoiceResult::Answered {}
    );
}

// Kills: a person's interrupt that records the refusal's end the run engine writes (a settlement
// row, a refused move or a daemon-end mark), and a cancel no byte of which was written answered
// as settled or with the choice let go instead of held again.
#[rstest]
#[case::written(None)]
#[case::unsent(Some(ClaudeWriteDelivery::Unsent))]
#[tokio::test]
async fn a_persons_interrupt_cancels_the_refusal_and_delivers_none_of_its_end(
    #[case] failure: Option<ClaudeWriteDelivery>,
) {
    let (delivered, ends) = (Delivered::default(), Delivered::default());
    let dialogs = dialogs(&delivered, &ends);
    let is_written = failure.is_none();
    let mut first_failure = failure;
    let mut channel = MockClaudeProcessChannel::new();
    channel
        .expect_answer_inbound_request()
        .withf(|request_id, answer| {
            request_id.wire == "dialog-1"
                && answer.as_ref().expect("a successful reply").get()
                    == r#"{"behavior":"cancelled"}"#
        })
        .times(if is_written { 1 } else { 2 })
        .returning(move |_, _| {
            let failure = first_failure.take();
            async move {
                match failure {
                    None => ClaudeWriteAttempt::Written,
                    Some(delivery) => ClaudeWriteAttempt::Failed {
                        delivery,
                        cause: std::io::Error::other("the pipe closed before the line"),
                    },
                }
            }
            .boxed()
        });
    let session = session(&channel);
    let run = bound_run();
    let (kind, payload) = REFUSAL;
    dialogs
        .take_dialog(
            &session,
            ClaudeInboundRequestId::new("dialog-1".to_owned()),
            &dialog(kind, payload),
            run.clone(),
        )
        .await;

    let settled = dialogs
        .settle_for_interrupt(&session, run.run_id, false)
        .await;
    let settled_again = dialogs
        .settle_for_interrupt(&session, run.run_id, false)
        .await;

    assert_eq!(settled.ok(), is_written.then_some(true));
    assert_eq!(
        settled_again.expect("the second cancel is written or finds nothing held"),
        !is_written
    );
    assert_eq!(taken(&delivered), ["refusalRequested", "WaitingForInput"]);
    assert_eq!(taken(&ends), Vec::<String>::new());
}

// What each delivery was, in the order handed over: a row's kind or a move's target state.
type Delivered = Arc<Mutex<Vec<String>>>;

fn label(delivery: &InboundDelivery<'static>) -> String {
    match delivery {
        InboundDelivery::RunLifecycle { change, .. } => format!("{:?}", change.entry.state()),
        InboundDelivery::UnstampedRow { row, .. } => match row {
            UnstampedRow::AgentRunRefusalChoiceRequested(_) => "refusalRequested".to_owned(),
            UnstampedRow::AgentRunRefusalChoiceResolved(_) => "refusalResolved".to_owned(),
            UnstampedRow::AgentRunUsageCreditsChoiceRequested(_) => "creditsRequested".to_owned(),
            UnstampedRow::AgentRunUsageCreditsChoiceResolved(payload) => {
                format!("creditsResolved:{}", serde_json::json!(payload.choice))
            }
            UnstampedRow::ApprovalReviewerFlagged(_) => "otherRow".to_owned(),
        },
        InboundDelivery::TurnBoundary { .. }
        | InboundDelivery::TurnSteered { .. }
        | InboundDelivery::RunContinued { .. }
        | InboundDelivery::ChildRun { .. }
        | InboundDelivery::ChildRunParentCorrected { .. }
        | InboundDelivery::RunMarker { .. }
        | InboundDelivery::LiveRunState { .. }
        | InboundDelivery::ThinkingUpdate { .. }
        | InboundDelivery::SessionNotice { .. }
        | InboundDelivery::SessionEvent { .. }
        | InboundDelivery::MachineEvent { .. }
        | InboundDelivery::PermissionAsk { .. }
        | InboundDelivery::SessionRow { .. }
        | InboundDelivery::AfterRunRow { .. } => "otherDelivery".to_owned(),
    }
}

fn dialogs(
    delivered: &Delivered,
    ends: &Delivered,
) -> ClaudeProviderDialogs<MockClaudeDialogPorts> {
    let mut ports = MockClaudeDialogPorts::new();
    let sink = Arc::clone(delivered);
    ports
        .expect_deliver()
        .returning(move |_session_id, delivery| {
            sink.lock()
                .expect("the sink is never poisoned")
                .push(label(&delivery));
            async { Some(InboundOutcome::Published) }.boxed()
        });
    ports
        .expect_event_ids_for_messages()
        .returning(|_, _| async { Vec::new() }.boxed());
    let (marked, confirmed, released) = (Arc::clone(ends), Arc::clone(ends), Arc::clone(ends));
    ports
        .expect_mark_daemon_ended()
        .returning(move |_, is_confirmed| {
            marked
                .lock()
                .expect("the sink is never poisoned")
                .push(format!("mark:{is_confirmed}"));
        });
    ports.expect_confirm_daemon_end().returning(move |_| {
        confirmed
            .lock()
            .expect("the sink is never poisoned")
            .push("confirm".to_owned());
    });
    ports.expect_release_daemon_end().returning(move |_| {
        released
            .lock()
            .expect("the sink is never poisoned")
            .push("release".to_owned());
    });
    ClaudeProviderDialogs::new(ports)
}

fn session(channel: &MockClaudeProcessChannel) -> ClaudeDialogSession<'_> {
    ClaudeDialogSession {
        session_id: SessionId::try_from(mint_uuid_v7()).expect("a minted UUID is a session id"),
        channel,
        running_model: "claude-opus-5",
        offered_models: &[],
        provider_account_id: test_provider_account_id(),
    }
}

fn bound_run() -> ClaudeBoundRun {
    ClaudeBoundRun {
        run_id: RunId::try_from(mint_uuid_v7()).expect("a minted UUID is a run id"),
        binding_id: RuntimeBindingId::new("binding".to_owned()).expect("a binding id"),
    }
}

fn dialog(kind: &str, payload: &str) -> ClaudeUserDialog {
    ClaudeUserDialog {
        dialog_kind: Some(kind.to_owned()),
        payload: Some(RawValue::from_string(payload.to_owned()).expect("a JSON payload")),
    }
}

fn answer_params(
    session: &ClaudeDialogSession<'_>,
    run: &ClaudeBoundRun,
    answer: ProviderChoiceAnswer,
) -> AnswerProviderChoiceParams {
    AnswerProviderChoiceParams {
        session_id: session.session_id,
        run_id: run.run_id,
        answer,
    }
}

fn taken(sink: &Delivered) -> Vec<String> {
    sink.lock().expect("the sink is never poisoned").clone()
}

// A channel whose every answer is written, each one recorded with its request id.
fn writing_channel(written: &Arc<Mutex<Vec<(String, String)>>>) -> MockClaudeProcessChannel {
    let mut channel = MockClaudeProcessChannel::new();
    let sink = Arc::clone(written);
    channel
        .expect_answer_inbound_request()
        .returning(move |request_id, answer| {
            sink.lock().expect("the sink is never poisoned").push((
                request_id.wire,
                answer.expect("a successful reply").get().to_owned(),
            ));
            async { ClaudeWriteAttempt::Written }.boxed()
        });
    channel
}
