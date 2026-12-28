//! An agent's message to a Codex session typed in a terminal, on a seat of its own: a connection
//! to the terminal service that resumes the conversation for this exchange alone, writes the
//! message as a turn of its own when the conversation is idle or steers it into the turn running,
//! hands back the end of a turn it started, and lets the conversation go once the exchange's turn
//! ended and no command of it still runs.

use std::sync::Arc;

use serde::Deserialize;
use serde_json::Value;
use serde_json::value::RawValue;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::contract::error::read_provider_words;
use sidekicks_provider::driver::session_messages::SessionMessageDelivery;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use super::seat::{TerminalSeat, hold_while_commands_run};
use super::{CodexTerminalExchangeError, TerminalDispatch, require_terminal_session};
use crate::app_server_protocol::{
    ITEM_COMPLETED_METHOD, TURN_COMPLETED_METHOD, TURN_START_METHOD, TURN_STEER_METHOD,
    TurnItemsView, TurnSteerParams, USER_MESSAGE_ITEM_TYPE, UserInput,
};
use crate::attachments::compose_codex_text_input;
use crate::delivery::rows::{is_codex_tool_item, item_type};
use crate::messages::{CODEX_TURN_FAILED_UNNAMED_NOTICE, CodexArrivalMoment};
use crate::service::supervisor::CodexService;
use crate::service::trust::ThreadHooks;
use crate::session::errors::CodexError;
use crate::session::establishment::adoption::request_bare_thread_resume;
use crate::session::history::{
    read_codex_resumed_newest_turn, read_codex_turn, read_codex_turn_reply,
};
use crate::session::owed_turn_ends::{is_codex_turn_in_progress, read_codex_listed_turn};
use crate::session::peer_delivery::compose_codex_message;
use crate::session::side_questions::copy_turn::{CopyFrameReading, CopyTurnMeter};
use crate::thread::settings::CodexTurnStartParams;
use crate::thread::view::{read_steered_turn_id, read_turn_id};
use crate::transport::connection::{CodexAppServerConnection, read_codex_object};
use crate::turn_evidence::CodexTurnStatus;

// The cause of a turn the terminal service's stop cut off, which Codex lists as interrupted with
// no end time once the service is back; a wait reads `<name> failed · <cause>`.
const CODEX_TURN_CUT_OFF_NOTICE: &str = "Codex's service stopped before it answered";

/// The user item proves delivery. Only a turn the message opened has an answer.
pub(super) struct CodexTerminalDelivery {
    pub(super) turn_id: String,
    pub(super) echoed: oneshot::Receiver<bool>,
    pub(super) ended: Option<oneshot::Receiver<CodexTerminalTurnEnd>>,
}

/// How the turn a message started ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CodexTerminalTurnEnd {
    /// The turn ended with no failure, completed or stopped by the person in their terminal.
    Answered {
        /// The turn's last reply, `None` where it wrote none.
        reply: Option<String>,
    },
    /// The turn failed, or the service's stop cut it off; a failed turn's partial reply is never
    /// its answer.
    Failed {
        /// Codex's own notice of the failure, else the daemon's.
        notice: String,
    },
}

/// Delivers `message` into `thread_id`, a conversation a person typed in a terminal inside
/// `service`, which is up, on a seat the service's tasks hold until the exchange is over. Fails
/// with `GivenUp` when no terminal holds the conversation, and as the seat's connection, its
/// resume or the message's request fails.
pub(super) async fn deliver_to_terminal_session(
    service: &CodexService,
    (primary, admission): TerminalDispatch,
    thread_id: &str,
    message: &SessionMessageDelivery,
) -> Result<CodexTerminalDelivery, CodexTerminalExchangeError> {
    if admission.is_cancelled() {
        return Err(withdrawn().into());
    }
    require_terminal_session(service, thread_id).await?;
    let conversations = service.terminal_conversations();
    let mut seat = TerminalSeat::open(service, thread_id, None).await?;
    // Held from the resume to the write, so two sends never both read the conversation idle and
    // both open a turn: the second reads the first's turn running and steers into it.
    let _writing = tokio::select! {
        biased;
        () = admission.cancelled() => return Err(withdrawn().into()),
        writing = conversations.write_turn(thread_id) => writing,
    };
    if !Arc::ptr_eq(&primary, &service.connection()?) {
        return Err(withdrawn().into());
    }
    let resumed =
        request_bare_thread_resume(&seat.connection, thread_id, TurnItemsView::NotLoaded).await?;
    let sent = write_message(&mut seat, &resumed, message, service, &admission).await;
    let (turn_id, ended) = match sent {
        Ok(TerminalWrite::Started(id)) => (id, Some(oneshot::channel())),
        Ok(TerminalWrite::Steered(id)) => (id, None),
        Err(error) => {
            // The resumed conversation can own a command even if our write was withdrawn.
            service
                .dependencies()
                .tasks
                .spawn(hold_while_commands_run(seat));
            return Err(error.into());
        }
    };
    let (echo, echoed) = oneshot::channel();
    let (ended, answer) = ended.unzip();
    let delivery = CodexTerminalDelivery {
        turn_id: turn_id.clone(),
        echoed,
        ended: answer,
    };
    let message_id = message.message_id.to_string();
    service.dependencies().tasks.spawn(async move {
        let Some(turn_end) = read_turn_end(&mut seat, &turn_id, Some((message_id, echo))).await
        else {
            // Let the sender reread the turn. A notification gap can leave the
            // connection alive and still responsible for background commands.
            drop(ended);
            if seat.frames.check().is_err() {
                hold_while_commands_run(seat).await;
            }
            return;
        };
        if let Some(ended) = ended {
            // A sender that stopped waiting has no use for the turn's end.
            let _unheard = ended.send(turn_end);
        }
        hold_while_commands_run(seat).await;
    });
    Ok(delivery)
}

// Only a turn still running at resume can deliver its end on the new seat.
enum SeatRead {
    Watched(Option<CodexTerminalTurnEnd>),
    Ended(Box<RawValue>),
    ReadList,
}

/// How the turn `turn_id` of `thread_id` on `service`, which is up, ended, read again once a
/// seat's connection ended before it did: from the conversation's stored turn list on the
/// daemon's own connection where the turn ended, whether or not a terminal still holds the
/// conversation, its reply read from its items only where it answered, else on a new seat until
/// it ends. A resumed seat stays until its background commands finish. A
/// turn the list does not hold, which the service's stop lost from its record, failed as one that
/// stop cut off. `None` where that seat's connection ended first too. Fails as the reads fail.
pub(super) async fn reread_turn_end(
    service: &CodexService,
    thread_id: &str,
    turn_id: &str,
) -> Result<Option<CodexTerminalTurnEnd>, CodexError> {
    let connection = service.connection()?;
    if let Some(end) = read_stored_turn_end(&connection, thread_id, turn_id).await? {
        return Ok(Some(end));
    }
    let mut seat = TerminalSeat::open(service, thread_id, None).await?;
    let watched = turn_id.to_owned();
    let (mut answer, reading) = oneshot::channel();
    // Another target can win the wait while the resume is in flight. Finish that bounded
    // request, then stop watching as soon as the caller leaves. The seat's claim kept
    // the service's own command watcher from taking another seat.
    service.dependencies().tasks.spawn(async move {
        let newest = match request_bare_thread_resume(
            &seat.connection,
            &seat.thread_id,
            TurnItemsView::NotLoaded,
        )
        .await
        {
            Ok(reply) => read_codex_resumed_newest_turn(&reply),
            Err(error) => {
                let _unheard = answer.send(Err(error));
                return;
            }
        };
        let read = match newest.filter(|turn| turn.id == watched) {
            Some(turn) if is_codex_turn_in_progress(&turn.turn) => {
                SeatRead::Watched(tokio::select! {
                    biased;
                    () = answer.closed() => None,
                    end = read_turn_end(&mut seat, &watched, None) => end,
                })
            }
            Some(turn) => SeatRead::Ended(turn.turn),
            None => SeatRead::ReadList,
        };
        let _unheard = answer.send(Ok(read)).is_err();
        hold_while_commands_run(seat).await;
    });
    let Ok(read) = reading.await else {
        return Ok(None);
    };
    match read? {
        SeatRead::Watched(end) => Ok(end),
        SeatRead::Ended(turn) => read_ended_turn(&connection, thread_id, turn_id, &turn)
            .await
            .map(Some),
        SeatRead::ReadList => read_stored_turn_end(&connection, thread_id, turn_id).await,
    }
}

/// How the turn `turn_id` of `thread_id` ended, read from the conversation's stored turn list on
/// `connection`, a service that does not hold the conversation, which lists a turn still running
/// elsewhere as interrupted with no end time: answered only for a turn that completed, failed, or
/// was interrupted with an end time, its reply read from its items only where it answered; `None`
/// for any other, a turn the list does not hold among them. Fails as the reads fail.
pub(crate) async fn read_settled_turn_end(
    connection: &CodexAppServerConnection,
    thread_id: &str,
    turn_id: &str,
) -> Result<Option<CodexTerminalTurnEnd>, CodexError> {
    let Some(listed) = read_codex_turn(connection, thread_id, turn_id).await? else {
        return Ok(None);
    };
    let state = read_codex_listed_turn(&listed.turn);
    let is_settled = match state.status {
        Some(CodexTurnStatus::Completed | CodexTurnStatus::Failed) => true,
        Some(CodexTurnStatus::Interrupted) => state.has_completed_at,
        Some(CodexTurnStatus::InProgress) | None => false,
    };
    if !is_settled {
        return Ok(None);
    }
    read_ended_turn(connection, thread_id, turn_id, &listed.turn)
        .await
        .map(Some)
}

impl CodexTerminalTurnEnd {
    /// Share only the provider's scrubbed explanation with the sending session.
    pub(super) fn provider_failure(words: &str) -> Self {
        Self::Failed {
            notice: read_provider_words(words).map_or_else(
                || CODEX_TURN_FAILED_UNNAMED_NOTICE.to_owned(),
                FreeFormText::into_string,
            ),
        }
    }

    // The end of the turn `turn`, as a `turn/completed` frame or `thread/turns/list` writes it,
    // which wrote `reply` last: failed where its error carries a notice, where it failed with none,
    // and where it is interrupted with no end time, which only the service's stop leaves; else
    // answered, a turn the person stopped in their terminal among them.
    fn of(turn: Option<&RawValue>, reply: Option<String>) -> Self {
        #[derive(Deserialize)]
        struct EndedTurn {
            error: Option<Value>,
        }
        let Some(turn) = turn else {
            return Self::Answered { reply };
        };
        let state = read_codex_listed_turn(turn);
        let error = read_codex_object::<EndedTurn>(turn.get()).and_then(|ended| ended.error);
        let notice = error
            .as_ref()
            .and_then(|error| error.get("message")?.as_str())
            .filter(|notice| !notice.trim().is_empty());
        let failed = |notice: &str| Self::Failed {
            notice: notice.to_owned(),
        };
        match (notice, state.status) {
            (Some(notice), _) => Self::provider_failure(notice),
            (None, Some(CodexTurnStatus::Failed)) => failed(CODEX_TURN_FAILED_UNNAMED_NOTICE),
            (None, Some(CodexTurnStatus::Interrupted)) if !state.has_completed_at => {
                failed(CODEX_TURN_CUT_OFF_NOTICE)
            }
            (None, _) => Self::Answered { reply },
        }
    }
}

// Only the sender who opened a turn owns its answer.
enum TerminalWrite {
    Started(String),
    Steered(String),
}

/// A listing or hook check made before a change cannot authorize a later write.
pub(super) fn withdrawn() -> CodexError {
    CodexError::Transport {
        detail: "The Codex terminal service changed before the message could be sent.".to_owned(),
        cause: None,
    }
}

// A withdrawal can end the tool wait. Once a request queues, always await its receipt.
async fn write_message(
    seat: &mut TerminalSeat,
    resumed: &RawValue,
    message: &SessionMessageDelivery,
    service: &CodexService,
    admission: &CancellationToken,
) -> Result<TerminalWrite, CodexError> {
    if admission.is_cancelled() {
        return Err(withdrawn());
    }
    if let Some(hooks) = ThreadHooks::inherited(service).await? {
        // Dropping a queued hook listing mid-flush would close the seat and
        // could end a command still running on this conversation.
        hooks
            .confirm(&seat.connection, &seat.thread_id, resumed)
            .await?;
    }
    let running_turn = if let Some(running) = read_codex_resumed_newest_turn(resumed)
        && is_codex_turn_in_progress(&running.turn)
        && await_tool_boundary(seat, &running.id, admission).await?
    {
        Some(running.id)
    } else {
        None
    };
    seat.frames.check()?;
    let overflow = seat.frames.overflow();
    match running_turn {
        None => {
            let reply = seat
                .connection
                .request_guarded_start(
                    TURN_START_METHOD,
                    &terminal_turn_params(
                        &seat.thread_id,
                        compose_message_input(message, CodexArrivalMoment::Idle),
                        Some(message.message_id.to_string()),
                    ),
                    &[admission, &overflow],
                )
                .await?;
            let turn = read_turn_id(&reply, TURN_START_METHOD).map_err(|error| {
                tracing::debug!(
                    error = &error as &(dyn std::error::Error + 'static),
                    "the terminal turn start could not be confirmed"
                );
                crate::session::establishment::continuation::receipt::unconfirmed(TURN_START_METHOD)
            })?;
            Ok(TerminalWrite::Started(turn))
        }
        Some(running) => {
            let reply = seat
                .connection
                .request_guarded_start(
                    TURN_STEER_METHOD,
                    &TurnSteerParams {
                        thread_id: seat.thread_id.clone(),
                        input: vec![compose_message_input(message, CodexArrivalMoment::MidTurn)],
                        expected_turn_id: running.clone(),
                        client_user_message_id: Some(message.message_id.to_string()),
                        additional_context: None,
                        responsesapi_client_metadata: None,
                        responsesapi_client_metadata_patch: None,
                    },
                    &[admission, &overflow],
                )
                .await?;
            Ok(TerminalWrite::Steered(
                read_steered_turn_id(&reply).unwrap_or(running),
            ))
        }
    }
}

// The text of `message` landing at `moment`, as one input item.
fn compose_message_input(
    message: &SessionMessageDelivery,
    moment: CodexArrivalMoment,
) -> UserInput {
    compose_codex_text_input(compose_codex_message(message, moment).into_string())
}

/// A terminal turn inherits the conversation's settings and environments.
pub(super) fn terminal_turn_params(
    thread_id: &str,
    input: UserInput,
    client_user_message_id: Option<String>,
) -> CodexTurnStartParams {
    CodexTurnStartParams {
        additional_context: None,
        cyber_access_program: None,
        skill_pack: Arc::default(),
        thread_id: thread_id.to_owned(),
        input: vec![input],
        approvals_reviewer: None,
        collaboration_mode: None,
        model: None,
        client_user_message_id,
        turn_trigger: None,
        root_turn_id: None,
        output_schema: None,
        effort: None,
        service_tier: None,
        service_tier_for_turn: None,
        environments: None,
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CompletedItem {
    turn_id: Option<String>,
    item: serde_json::Map<String, Value>,
}

async fn await_tool_boundary(
    seat: &mut TerminalSeat,
    turn_id: &str,
    admission: &CancellationToken,
) -> Result<bool, CodexError> {
    while let Some((method, params)) = tokio::select! {
        biased;
        () = admission.cancelled() => return Err(withdrawn()),
        frame = seat.next_frame() => frame,
    } {
        if method == TURN_COMPLETED_METHOD && read_turn_id(&params, &method)? == turn_id {
            return Ok(false);
        }
        if method == ITEM_COMPLETED_METHOD
            && let Some(frame) = read_codex_object::<CompletedItem>(params.get())
            && frame.turn_id.as_deref() == Some(turn_id)
            && is_codex_tool_item(&frame.item)
        {
            return Ok(true);
        }
    }
    seat.frames.check()?;
    Err(CodexError::Transport {
        detail: "Codex disconnected before taking the message.".to_owned(),
        cause: None,
    })
}

// The end of the turn `turn_id` of `thread_id` as the conversation's stored turn list holds it:
// failed as cut off where the list lacks it, `None` while it is still in progress.
async fn read_stored_turn_end(
    connection: &CodexAppServerConnection,
    thread_id: &str,
    turn_id: &str,
) -> Result<Option<CodexTerminalTurnEnd>, CodexError> {
    let Some(listed) = read_codex_turn(connection, thread_id, turn_id).await? else {
        return Ok(Some(CodexTerminalTurnEnd::Failed {
            notice: CODEX_TURN_CUT_OFF_NOTICE.to_owned(),
        }));
    };
    if is_codex_turn_in_progress(&listed.turn) {
        return Ok(None);
    }
    read_ended_turn(connection, thread_id, turn_id, &listed.turn)
        .await
        .map(Some)
}

// How the ended turn `turn`, `turn_id` of `thread_id`, ended, its reply read from its items only
// where it answered.
async fn read_ended_turn(
    connection: &CodexAppServerConnection,
    thread_id: &str,
    turn_id: &str,
    turn: &RawValue,
) -> Result<CodexTerminalTurnEnd, CodexError> {
    Ok(match CodexTerminalTurnEnd::of(Some(turn), None) {
        CodexTerminalTurnEnd::Answered { .. } => CodexTerminalTurnEnd::Answered {
            reply: read_codex_turn_reply(connection, thread_id, turn_id).await?,
        },
        failed @ CodexTerminalTurnEnd::Failed { .. } => failed,
    })
}

// Reads the seat's frames until the turn `turn_id` ended, its last reply kept; `None` once the
// seat's connection dropped first.
async fn read_turn_end(
    seat: &mut TerminalSeat,
    turn_id: &str,
    mut pending: Option<(String, oneshot::Sender<bool>)>,
) -> Option<CodexTerminalTurnEnd> {
    #[derive(Deserialize)]
    struct EndedFrame {
        turn: Option<Box<RawValue>>,
    }
    // The terminal's turns are the person's, never metered here, so the meter knows no model.
    let mut meter = CopyTurnMeter::new(seat.thread_id.clone(), None, None);
    let mut reply = None;
    while let Some((method, params)) = seat.next_frame().await {
        if method == TURN_COMPLETED_METHOD
            && read_turn_id(&params, &method).ok().as_deref() != Some(turn_id)
        {
            continue;
        }
        if method == ITEM_COMPLETED_METHOD
            && let Some(frame) = read_codex_object::<CompletedItem>(params.get())
        {
            if frame.turn_id.as_deref() != Some(turn_id) {
                continue;
            }
            if item_type(&frame.item) == Some(USER_MESSAGE_ITEM_TYPE)
                && let Some((message_id, _)) = &pending
                && frame.item.get("clientId").and_then(Value::as_str) == Some(message_id.as_str())
                && let Some((_, echo)) = pending.take()
            {
                let _unheard = echo.send(true);
            }
        }
        match meter.read_frame(&method, &params) {
            CopyFrameReading::Reply(text) => reply = Some(text),
            CopyFrameReading::Ended(_) => {
                if let Some((_, echo)) = pending.take() {
                    let _unheard = echo.send(false);
                }
                let turn =
                    read_codex_object::<EndedFrame>(params.get()).and_then(|ended| ended.turn);
                return Some(CodexTerminalTurnEnd::of(turn.as_deref(), reply));
            }
            CopyFrameReading::Usage(_) | CopyFrameReading::Other => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use serde_json::json;
    use sidekicks_contracts::session::controls::methods::PermissionLevel;
    use sidekicks_provider::driver::session_messages::{
        SessionMessageDelivery, SessionMessageKind, SessionMessageSender, SessionMessageSent,
        SessionMessageTarget,
    };
    use sidekicks_provider::driver::test_registry::{
        RecordedQueue, new_message_id, new_session_id,
    };
    use sidekicks_provider::port::session_message_reading_publisher::{
        SessionMessageReading, SessionMessageReadingPublisher,
    };
    use sidekicks_std::mutex_lock::lock;
    use sidekicks_std::port_registration::PortRegistration;
    use tokio_util::task::TaskTracker;

    use crate::service::registry::CodexServiceRegistry;
    use crate::service::supervisor::test_service::start_scripted_terminal_service;
    use crate::terminal_session::TERMINAL_RECONNECT_WINDOW;

    /// The conversation a person typed in a terminal.
    const THREAD: &str = "typed-thread";

    /// How long a test gives the seat to send a request it must not send.
    const QUIET: Duration = Duration::from_millis(200);

    /// How long the test waits before it counts a step as stuck.
    const DEADLOCK_BOUND: Duration = Duration::from_secs(10);

    // Kills: a send to a service away within the window that blocks or reads nothing instead of
    // held, a held message whose terminal closed meanwhile left with no final reading or one
    // without the reopen line, and a service away past the window that is still asked.
    #[tokio::test(start_paused = true)]
    async fn a_send_to_a_terminal_session_its_service_left_reads_held_then_the_reopen_line() {
        let mut scripted = start_scripted_terminal_service();
        let registry = CodexServiceRegistry::holding(&scripted);
        let recorded = Arc::new(RecordedQueue::default());
        let readings: Arc<PortRegistration<Arc<dyn SessionMessageReadingPublisher>>> =
            Arc::new(PortRegistration::new("session message readings"));
        readings
            .register(Arc::clone(&recorded) as _)
            .expect("the readings register once");
        let tasks = TaskTracker::new();
        let reopen = format!("Reopen it in a terminal: codex resume {THREAD}");

        let connection = scripted.publish_reconnecting();
        tokio::time::advance(TERMINAL_RECONNECT_WINDOW / 2).await;
        let held = registry
            .deliver_session_message_to_terminal(THREAD, delivery(), &readings, &tasks)
            .await
            .expect("a held send is answered at once");
        let held_readings = lock(&recorded.readings).clone();
        scripted.publish_up(connection);
        let loaded = scripted.next_request("thread/loaded/list").await;
        scripted
            .script
            .answer(&loaded, &json!({"data": [], "nextCursor": null}));
        tokio::time::timeout(DEADLOCK_BOUND, async {
            while lock(&recorded.readings).len() < 2 {
                recorded.changed.notified().await;
            }
        })
        .await
        .expect("the held message reaches a final reading");

        let _down = scripted.publish_crash_loop();
        tokio::time::advance(TERMINAL_RECONNECT_WINDOW).await;
        let given_up = registry
            .deliver_session_message_to_terminal(THREAD, delivery(), &readings, &tasks)
            .await
            .expect("a send past the window is answered");

        assert_eq!(held, SessionMessageSent::Sent);
        assert!(
            matches!(
                held_readings.as_slice(),
                [SessionMessageReading::Held { .. }]
            ),
            "{held_readings:?}"
        );
        assert!(
            matches!(
                lock(&recorded.readings).get(1),
                Some(SessionMessageReading::Refused { reason: Some(reason), .. })
                    if *reason == reopen
            ),
            "the closed terminal's message reads the reopen line"
        );
        assert_eq!(given_up, SessionMessageSent::Refused { words: reopen });
        let sent = scripted.script.next_sent_within(QUIET).await;
        assert!(sent.is_none(), "nothing reaches the service: {sent:?}");
    }

    // A message from another session to the terminal conversation.
    fn delivery() -> SessionMessageDelivery {
        SessionMessageDelivery {
            target: SessionMessageTarget::Terminal(THREAD.to_owned()),
            message_id: new_message_id(),
            sender: SessionMessageSender::Session(new_session_id()),
            sender_name: "planner".to_owned(),
            attachments: Vec::new(),
            kind: SessionMessageKind::Message {
                body: "Run the release checks.".to_owned(),
                sender_level: PermissionLevel::Ask,
                hop_chain: Vec::new(),
            },
        }
    }
}
