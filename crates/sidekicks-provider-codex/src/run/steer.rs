//! Steering a Codex run's live turn with `turn/steer`. A steer is registered on the session's
//! record before it is written, as sent and not yet echoed on its turn, since Codex can write the
//! message's echo before it answers the request; steers on one conversation go out one at a time,
//! each once Codex answered the one before, in the order they were registered; and none is sent
//! into a turn that ended or that an interrupt is stopping. A steer the person's own
//! `userPromptSubmit` hook keeps out of its turn is never echoed; at the turn's end it is paired
//! with the words of the hook handlers that refused it, and the steers a pause or a retry stopped
//! the turn under go back to the queue. The words a declined approval is followed by, and the note
//! the app steers into a waiting turn when the person moves its helpers to the background, go the
//! same way and keep their places among the turn's prompts, but are no messages: their echoes,
//! refusals and drops reach no queue. A hook's refusal of either is kept with the hook's own words
//! where it gave any, since nothing else records it.

use std::sync::Arc;

use futures::FutureExt;
use futures::future::{BoxFuture, Shared};
use sidekicks_contracts::provider::driver::length_limits::PROVIDER_FAILURE_DETAIL_MAX_LEN;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::controls::methods::SessionMode;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::callback_tool::BridgeGrant;
use sidekicks_provider::driver::contract::error::{DriverError, read_provider_words};
use sidekicks_provider::driver::message_handing::{
    HandMoment, MessageHanding, NextTurnHandMoment, PlanHandMoment,
};
use sidekicks_provider::driver::run_control::SteerTurnEndedError;
use sidekicks_provider::port::session_message_reading_publisher::{
    DeliveryBoundary, NoteReceipt, NoteSubmission, SessionMessageReadingPublisher,
};
use tokio::sync::oneshot;

use crate::app_server_protocol::{TURN_STEER_METHOD, TurnSteerParams, UserInput};
use crate::attachments::{
    CodexMessageSource, compose_codex_message_input, compose_codex_text_input,
};
use crate::delivery::frames::{CodexPromptHookRun, CodexTurnEnding};
use crate::input_limit::message_too_large_refusal;
use crate::intervention::CodexSteerAcknowledgment;
use crate::run::start::CodexInput;
use crate::session::errors::CodexError;
use crate::session::establishment::answer_steer::CodexAnswerTarget;
use crate::session::establishment::continuation::receipt;
use crate::session::inbound::{CodexSessionCall, CodexSessionInbound, CodexSessionInboundSender};
use crate::session::state::{CodexSessionRecord, CodexSteerContent, CodexTurnMessage};
use crate::thread::settings::CodexInputContext;
use crate::thread::view::read_steered_turn_id;
use crate::transport::connection::CodexAppServerConnection;

pub(crate) mod helper;

/// Codex takes steers between steps. The queue holds the next turn and handles priority.
pub(crate) const CODEX_MESSAGE_HANDING: MessageHanding = MessageHanding {
    hands_at: HandMoment::AtToolBoundary,
    hands_plan_at: PlanHandMoment::DuringBuild,
    can_withdraw: false,
    kept_by_process: false,
    reads_priority_message: false,
    hands_next_turn_at: NextTurnHandMoment::AtTurnEnd,
};

/// The words of Codex's refusals of a steer whose turn is no longer there to take it: it ended,
/// another turn runs, or the running turn takes no steer.
const CODEX_STEER_TURN_GONE_MESSAGES: [&str; 4] = [
    "no active turn to steer",
    "expected active turn id",
    "cannot steer a review turn",
    "compact turn",
];

/// Daemon input needs no catalog. A queued message retains its selections until dispatch.
pub(crate) enum CodexSteerInput {
    /// A daemon note or held answer with no selections.
    Ready(Vec<UserInput>),
    /// A queued message whose files are ready but skills still need the writing login.
    Message(CodexTurnMessage),
}

impl From<Vec<UserInput>> for CodexInput<CodexSteerInput> {
    fn from(input: Vec<UserInput>) -> Self {
        CodexSteerInput::Ready(input).into()
    }
}

/// One steer registered on its record and waiting to be written, off the session's task.
pub(crate) struct CodexSteerSend {
    source: CodexMessageSource,
    helper: Option<Box<helper::HelperSteer>>,
    additional_context: Option<CodexInputContext>,
    recipient: Box<dyn Fn(&BridgeGrant) -> bool + Send + Sync>,
    /// Recheck the held answer's original payer after the preceding send.
    pub(crate) held: Option<Arc<CodexAnswerTarget>>,
    connection: Arc<CodexAppServerConnection>,
    /// The run whose turn it goes into, which a refusal for its turn names.
    run_id: RunId,
    thread_id: String,
    /// Registered turn to withdraw if the sender leaves before taking the reply.
    pub(crate) turn_id: String,
    targeted_turn_id: String,
    message_id: QueueItemId,
    /// The conversation's steer before this one, which this one waits for.
    previous: Option<Shared<BoxFuture<'static, ()>>>,
    /// Dropped once this steer is answered, which lets the next one go.
    answered: oneshot::Sender<()>,
    /// A delivery note or correction waits for the exact prompt's echo.
    echo_receipt: Option<oneshot::Receiver<NoteReceipt>>,
}

/// What an ended turn's unechoed steers come to: those the person's own hook refused and the
/// steered words it refused that were no message (the app's helper move notes and a declined
/// approval's words), each with its words where it gave any, and those a pause or a retry stopped
/// the turn under, which the queue gives back.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct CodexEndedTurnSteers {
    /// The refused steers' messages and their hooks' words, in send order; `None` where the hooks
    /// gave none.
    pub(crate) refused: Vec<(
        QueueItemId,
        Option<FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>>,
    )>,
    /// The hooks' words for each refused helper move note or decline's words, in send order;
    /// `None` where the hooks gave none.
    pub(crate) blocked_steered_words: Vec<Option<FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>>>,
    /// The messages of the steers Codex dropped unsent, in send order.
    pub(crate) dropped: Vec<QueueItemId>,
}

/// The live turn a steer goes into: its conversation, the turn itself, the turn the steer names to
/// Codex, and the run the turn belongs to.
#[expect(
    clippy::struct_field_names,
    reason = "each member is an id, named for what it identifies"
)]
pub(crate) struct CodexSteeredTurn {
    /// The run, which a refusal for the turn names.
    pub(crate) run_id: RunId,
    /// The conversation.
    pub(crate) thread_id: String,
    /// The turn the steer is registered on.
    pub(crate) turn_id: String,
    /// The turn the steer names to Codex.
    pub(crate) targeted_turn_id: String,
}

/// Registers the steer `message_id` carrying `content` on `run_id`'s newest live turn, on the
/// session's task, before anything is written, as [`register_codex_steer_on_turn`] does.
/// `expected_turn_id`, where the caller pins one, is the turn the steer names to Codex. Fails with
/// `SteerTurnEnded` when the run has no live turn or an interrupt is stopping it, and as the
/// service's connection fails.
pub(crate) fn register_codex_steer(
    record: &mut CodexSessionRecord,
    run_id: RunId,
    expected_turn_id: Option<String>,
    message_id: QueueItemId,
    content: CodexSteerContent,
) -> Result<CodexSteerSend, DriverError> {
    let Some(turn_id) = record.newest_active_turn_for_run(run_id).map(str::to_owned) else {
        return Err(SteerTurnEndedError { run_id }.into());
    };
    let turn = CodexSteeredTurn {
        run_id,
        thread_id: record.thread_id.clone(),
        targeted_turn_id: expected_turn_id.unwrap_or_else(|| turn_id.clone()),
        turn_id,
    };
    register_codex_steer_on_turn(record, turn, message_id, content)
}

/// Registers the steer `message_id` carrying `content` on the live turn `turn`, on the session's
/// task, before anything is written: as sent and not yet echoed on that turn, and as the
/// conversation's newest steer, which the next one waits for. Fails with `SteerTurnEnded` when an
/// interrupt is stopping the turn, the hook route moved or a build instruction has no
/// confirmed Build turn, and as the connection fails.
pub(crate) fn register_codex_steer_on_turn(
    record: &mut CodexSessionRecord,
    turn: CodexSteeredTurn,
    message_id: QueueItemId,
    content: CodexSteerContent,
) -> Result<CodexSteerSend, DriverError> {
    let CodexSteeredTurn {
        run_id,
        thread_id,
        turn_id,
        targeted_turn_id,
    } = turn;
    if record.needs_hook_fork
        || record.interrupting_turn_ids.contains(&turn_id)
        || (content == CodexSteerContent::Correction && targeted_turn_id != turn_id)
    {
        return Err(SteerTurnEndedError { run_id }.into());
    }
    // Thread settings cannot change a running turn's collaboration mode. A review or an
    // adopted turn with no confirmed start has no matching Build input either.
    if content == CodexSteerContent::Build
        && (targeted_turn_id != turn_id
            || record.session_mode != SessionMode::Build
            || record
                .turn_input_by_turn_id
                .get(&turn_id)
                .is_none_or(|input| input.opening_mode != Some(SessionMode::Build)))
    {
        return Err(SteerTurnEndedError { run_id }.into());
    }
    let connection = record.service.connection()?;
    let echo_receipt = record
        .unechoed_steers_by_turn_id
        .entry(turn_id.clone())
        .or_default()
        .register(message_id, content);
    let previous = record.last_steer_send.take();
    let (answered, answer) = oneshot::channel::<()>();
    let waited = previous.clone();
    let settled: BoxFuture<'static, ()> = async move {
        if let Some(waited) = waited {
            waited.await;
        }
        // Answered or dropped, the steer is settled either way.
        let _settled = answer.await;
    }
    .boxed();
    record.last_steer_send = Some(settled.shared());
    Ok(CodexSteerSend {
        source: CodexMessageSource::of(record),
        helper: None,
        additional_context: record.input_context(&thread_id),
        recipient: Box::new(record.bridge_recipient()),
        held: None,
        connection,
        run_id,
        thread_id,
        turn_id,
        targeted_turn_id,
        message_id,
        previous,
        answered,
        echo_receipt,
    })
}

/// Steers one message, or what else `content` names, into `run_id`'s live turn, off the session's
/// task: registers it on the session's task before anything is written, waits for its `input`,
/// writes it once the steer before it was answered, and takes it back when Codex surely did not
/// take it: refused, or never sent; one whose answer never came keeps its place.
/// `target` pins the turn or the calling conversation. Answers the turn it
/// targeted and the turn Codex acknowledged. Fails with `SteerTurnEnded` when the run has no live
/// turn, an interrupt is stopping it, its session's task ended or Codex refused it for its turn,
/// with `session.message.tooLarge` when its text passes Codex's input limit, and as `input` and the
/// request fail.
pub(crate) async fn steer_codex_run<Input: Into<CodexInput<CodexSteerInput>>>(
    inbound: &CodexSessionInboundSender,
    run_id: RunId,
    target: Option<crate::intervention::CodexSteerTarget>,
    message_id: QueueItemId,
    content: CodexSteerContent,
    input: impl Future<Output = Result<Input, DriverError>>,
) -> Result<CodexSteerAcknowledgment, DriverError> {
    let mut send = begin_steer(inbound, run_id, target, message_id, content).await?;
    let echo = send.echo_receipt.take();
    let sent = send_registered_codex_steer(inbound, send, input).await;
    // A hook can still block an acknowledged steer. Dropping the turn or refusing the
    // prompt closes the receipt, leaving the results queued for the next turn.
    if let Some(echo) = echo
        && matches!(sent, Ok(_) | Err(DriverError::Unanswered(_)))
    {
        let receipt = if content == CodexSteerContent::Correction {
            // A missing or different turn is already unconfirmed. The approval
            // owner reports the failure without waiting for an unrelated prompt.
            if !matches!(&sent, Ok(reply) if reply.acknowledged_turn_id.as_ref() == Some(&reply.targeted_turn_id)) {
                return sent;
            }
            // A provider can acknowledge the steer before running a prompt hook.
            // Do not keep the original approval waiting on that hook indefinitely.
            tokio::time::timeout(crate::transport::connection::CODEX_REQUEST_TIMEOUT, echo)
                .await
                .map_err(|error| {
                    tracing::warn!(%run_id, %error, "Codex did not echo the correction in time");
                    receipt::unconfirmed(TURN_STEER_METHOD)
                })?
        } else {
            echo.await
        }
        .map_err(|error| {
            tracing::debug!(%run_id, %error, "the Codex turn closed its steer receipt");
            SteerTurnEndedError { run_id }
        })?;
        if receipt != NoteReceipt::Accepted {
            return Err(SteerTurnEndedError { run_id }.into());
        }
    }
    sent
}

async fn begin_steer(
    inbound: &CodexSessionInboundSender,
    run_id: RunId,
    target: Option<crate::intervention::CodexSteerTarget>,
    message_id: QueueItemId,
    content: CodexSteerContent,
) -> Result<CodexSteerSend, DriverError> {
    let (reply, replied) = oneshot::channel();
    let registered = if inbound
        .push(CodexSessionInbound::Call(CodexSessionCall::RegisterSteer {
            run_id,
            target,
            held: None,
            message_id,
            content,
            reply,
        }))
        .is_ok()
    {
        replied.await.ok()
    } else {
        None
    };
    // A session whose task ended has no turn left to steer.
    registered.unwrap_or_else(|| Err(SteerTurnEndedError { run_id }.into()))
}

/// Reserve the exact note input only after registration has pinned the thread and turn.
/// A lost echo leaves the submission on disk. Fails on a refused write or receipt error.
pub(crate) async fn steer_notes(
    inbound: &CodexSessionInboundSender,
    run_id: RunId,
    id: QueueItemId,
    port: &dyn SessionMessageReadingPublisher,
) -> Result<(), DriverError> {
    let mut send = begin_steer(inbound, run_id, None, id, CodexSteerContent::DeliveryNote).await?;
    // Never hold a claim while waiting for another note sender to finish.
    if let Some(previous) = send.previous.take() {
        previous.await;
    }
    let empty = send.params(vec![compose_codex_text_input(String::new())]);
    let submission = NoteSubmission {
        boundary: DeliveryBoundary::Tool,
        provider: crate::DESCRIPTOR.provider_id(),
        conversation: send.thread_id.clone(),
        input: id.to_string(),
        available_bytes: send.connection.request_room(TURN_STEER_METHOD, &empty),
        receipts: Some(send.connection.clone()),
    };
    let notes = match port.take_notes(inbound.session_id(), submission).await {
        Ok(Some(notes)) => notes,
        other => {
            withdraw_registration(inbound, send.turn_id, id);
            return other.map(drop);
        }
    };
    let echo = send
        .echo_receipt
        .take()
        .expect("a delivery note registers an echo");
    let sent = send_registered_codex_steer(inbound, send, async {
        Ok(vec![compose_codex_text_input(notes.text)])
    })
    .await;
    let receipt = if matches!(sent, Ok(_) | Err(DriverError::Unanswered(_))) {
        echo.await.unwrap_or(NoteReceipt::Unconfirmed)
    } else {
        NoteReceipt::Refused
    };
    (notes.settle)(receipt).await?;
    sent.map(drop)
}

/// Writes the steer `send` registered, off the session's task: waits for its `input`, writes it
/// once the steer before it was answered, and takes it back when Codex surely did not take it:
/// refused, or never sent; one whose answer never came keeps its place. Answers the turn it
/// targeted and the turn Codex acknowledged. Fails with `SteerTurnEnded` when Codex refused it for
/// its turn, with `session.message.tooLarge` when its text passes Codex's input limit, and as
/// `input` and the request fail.
pub(crate) async fn send_registered_codex_steer<Input: Into<CodexInput<CodexSteerInput>>>(
    inbound: &CodexSessionInboundSender,
    send: CodexSteerSend,
    input: impl Future<Output = Result<Input, DriverError>>,
) -> Result<CodexSteerAcknowledgment, DriverError> {
    let (run_id, turn_id, message_id) = (send.run_id, send.turn_id.clone(), send.message_id);
    // A steer whose input failed is dropped unsent, which lets the next one go.
    let (error, is_untaken) = match input.await {
        Ok(input) => match send_codex_steer(inbound, send, input.into()).await {
            Ok(acknowledged) => return Ok(acknowledged),
            // One whose answer never came may have been taken, its prompt hook run, so it keeps
            // its place among the turn's steers.
            Err(error) => {
                let is_untaken = !matches!(error, CodexError::Unanswered { .. });
                (read_steer_failure(run_id, error), is_untaken)
            }
        },
        Err(error) => (error, true),
    };
    if is_untaken {
        withdraw_registration(inbound, turn_id, message_id);
    }
    Err(error)
}

fn withdraw_registration(
    inbound: &CodexSessionInboundSender,
    turn_id: String,
    message_id: QueueItemId,
) {
    let _unheard = inbound
        .push(CodexSessionInbound::Call(CodexSessionCall::WithdrawSteer {
            turn_id,
            message_id,
        }))
        .is_ok();
}

/// Takes back a steer Codex did not take, on the session's task: it is no longer waited for on
/// its turn, so no interrupt lists it as canceled. A helper opening keeps
/// its own receipt even if the last steer is withdrawn.
pub(crate) fn withdraw_codex_steer(
    record: &mut CodexSessionRecord,
    turn_id: &str,
    message_id: QueueItemId,
) {
    if let Some(unechoed) = record.unechoed_steers_by_turn_id.get_mut(turn_id) {
        unechoed.withdraw(message_id);
        if unechoed.next_place == 0 {
            record.unechoed_steers_by_turn_id.remove(turn_id);
        }
    }
}

/// Takes the steer `client_message_id` Codex echoed on the turn `turn_id` out of the steers the
/// turn has yet to echo, on the session's task, answering the message's id and what it carried the
/// first time only, so its message is taken once; an echo of anything else answers `None`. A held
/// continuation the person's words reached, a message or a decline's, is held no longer, so its end
/// is its run's own; the app's note carries none of them and lets no hold go.
pub(crate) fn take_echoed_codex_steer(
    record: &mut CodexSessionRecord,
    thread_id: &str,
    turn_id: &str,
    client_message_id: &str,
) -> Option<(QueueItemId, CodexSteerContent)> {
    let echoed = QueueItemId::new(client_message_id).ok()?;
    let helper = record
        .delivery
        .child_run_by_thread_id
        .get(thread_id)
        .filter(|child| child.hook_turn_id.as_deref() == Some(turn_id))
        .and_then(|child| child.admission.as_ref())
        .map(|live| live.run_id);
    if let Some(run) = helper
        && record
            .helper_openings
            .get(&run)
            .is_some_and(|(item, _)| *item == echoed)
    {
        let (_, send) = record.helper_openings.remove(&run)?;
        // The queue may have recorded an unanswered start already. Its
        // dispatch still identifies this late receipt after the hand retires.
        return send
            .send(())
            .is_err()
            .then_some((echoed, CodexSteerContent::Helper(run)));
    }
    let pending = record.unechoed_steers_by_turn_id.get_mut(turn_id)?;
    let steer = pending
        .steers
        .iter()
        .find(|steer| steer.message_id == echoed)?;
    let matches = match steer.content {
        CodexSteerContent::Helper(run) => Some(run) == helper,
        CodexSteerContent::HelperMoveNote => true,
        CodexSteerContent::Message
        | CodexSteerContent::Build
        | CodexSteerContent::HeldAnswer
        | CodexSteerContent::DeclineFollowUp
        | CodexSteerContent::Correction
        | CodexSteerContent::DeliveryNote => thread_id == record.thread_id,
    };
    if !matches {
        return None;
    }
    let content = pending.take_echoed(echoed)?;
    match content {
        CodexSteerContent::Message
        | CodexSteerContent::Build
        | CodexSteerContent::HeldAnswer
        | CodexSteerContent::DeclineFollowUp
        | CodexSteerContent::Correction => {
            record.held_continuation_turn_ids.remove(turn_id);
        }
        CodexSteerContent::Helper(_)
        | CodexSteerContent::HelperMoveNote
        | CodexSteerContent::DeliveryNote => {}
    }
    Some((echoed, content))
}

/// Remembers, on the session's task, one run of the person's own `userPromptSubmit` hook on a
/// prompt of its turn, until that turn ends; a run naming no live turn is kept nowhere, since no
/// end would let it go.
pub(crate) async fn remember_codex_prompt_hook_run(
    record: &mut CodexSessionRecord,
    hook_run: CodexPromptHookRun,
) {
    let Some(turn_id) = hook_run
        .turn_id
        .clone()
        .filter(|turn_id| record.active_turn_run(turn_id).is_some())
    else {
        tracing::debug!(turn_id = ?hook_run.turn_id, "a codex prompt hook run names no live turn");
        return;
    };
    let blocked = hook_run.is_blocked || hook_run.is_stopped;
    let runs = record
        .prompt_hook_runs_by_turn_id
        .entry(turn_id.clone())
        .or_default();
    runs.push(hook_run);
    // The opening is the first group of handlers. Codex can end the turn before
    // acknowledging turn/start, when the delivery record is about to be retired.
    if blocked
        && read_refused_prompt_words(runs).len() == 1
        && let Some(opening) = record.delivery.turn_opening_by_turn_id.get(&turn_id)
    {
        opening.notes.blocked(&turn_id).await;
    }
}

/// Takes, on the session's task, the steers the turn `turn_id`, which ended `ending`, still holds
/// unechoed: those the person's own `userPromptSubmit` hook kept out of it, each with its hook's
/// words where it gave any, and, when a pause or a retry stopped it, the rest as dropped. An
/// interrupt's turn keeps the rest for the interrupt to take, and a turn that ended by itself lets
/// them go. Codex runs the hook on the turn's opening prompt and then on each steer it took, in
/// order, so the steer at place `p` is refused when the prompt after the opening's `p`th one was.
/// A decline's words and the app's note hold their places, and either one refused is answered with
/// its hooks' words alone.
pub(crate) fn take_blocked_codex_steers(
    record: &mut CodexSessionRecord,
    turn_id: &str,
    ending: CodexTurnEnding,
) -> CodexEndedTurnSteers {
    let prompts = read_refused_prompt_words(
        &record
            .prompt_hook_runs_by_turn_id
            .remove(turn_id)
            .unwrap_or_default(),
    );
    let Some(unechoed) = record.unechoed_steers_by_turn_id.get_mut(turn_id) else {
        return CodexEndedTurnSteers::default();
    };
    let mut refused = Vec::new();
    let mut blocked_steered_words = Vec::new();
    unechoed.steers.retain_mut(|steer| {
        let Some(Some(words)) = prompts.get(steer.place + 1) else {
            return true;
        };
        if let Some(receipt) = steer.receipt.take() {
            let _unheard = receipt.send(NoteReceipt::Refused);
        }
        match steer.content {
            CodexSteerContent::Helper(_)
            | CodexSteerContent::Message
            | CodexSteerContent::Build => {
                refused.push((steer.message_id, read_provider_words(words)));
            }
            CodexSteerContent::HeldAnswer => {}
            CodexSteerContent::DeclineFollowUp
            | CodexSteerContent::Correction
            | CodexSteerContent::HelperMoveNote
            | CodexSteerContent::DeliveryNote => {
                blocked_steered_words.push(read_provider_words(words));
            }
        }
        false
    });
    let dropped = match ending {
        CodexTurnEnding::Interrupted if !unechoed.steers.is_empty() => {
            return CodexEndedTurnSteers {
                refused,
                blocked_steered_words,
                dropped: Vec::new(),
            };
        }
        CodexTurnEnding::Paused | CodexTurnEnding::Retried => unechoed.message_ids(),
        CodexTurnEnding::Live | CodexTurnEnding::Interrupted => Vec::new(),
    };
    record.unechoed_steers_by_turn_id.remove(turn_id);
    CodexEndedTurnSteers {
        refused,
        blocked_steered_words,
        dropped,
    }
}

impl CodexSteerSend {
    fn params(&self, input: Vec<UserInput>) -> TurnSteerParams {
        TurnSteerParams {
            thread_id: self.thread_id.clone(),
            input,
            expected_turn_id: self.targeted_turn_id.clone(),
            client_user_message_id: Some(self.message_id.to_string()),
            additional_context: self.additional_context.clone(),
            responsesapi_client_metadata: None,
            responsesapi_client_metadata_patch: None,
        }
    }
}

// Writes a registered steer with `input` once the steer before it was answered.
async fn send_codex_steer(
    inbound: &CodexSessionInboundSender,
    mut send: CodexSteerSend,
    input: CodexInput<CodexSteerInput>,
) -> Result<CodexSteerAcknowledgment, CodexError> {
    if let Some(previous) = send.previous.take() {
        previous.await;
    }
    let (items, _skills_payer) = match input.payload {
        CodexSteerInput::Ready(items) => (items, None),
        CodexSteerInput::Message(message) if message.skills.is_empty() => {
            (compose_codex_message_input(&message, &[]), None)
        }
        CodexSteerInput::Message(message) => {
            let service = &send.source.service;
            let account = service
                .provider_account_id()
                .ok_or_else(crate::service::command::changed_command_home)?;
            let payer = service.hold_existing_payer(&account, &send.connection)?;
            let (items, _) = send
                .source
                .compose(&send.connection, &account, &[message])
                .await?;
            (items, Some(payer))
        }
    };
    let params = send.params(items);
    if let Some(held) = &send.held {
        let _payer = held.hold_steer(&send.connection)?;
        let pending = inbound.answer_echo.expect(
            &send.thread_id,
            Some((&send.targeted_turn_id, &held.answer)),
            send.message_id,
            send.run_id,
            &held.answer.hand,
        );
        let reply = send
            .connection
            .request_held_input(
                TURN_STEER_METHOD,
                &params,
                pending.remaining(),
                &held.guards(None),
                held.dispatch.as_ref(),
            )
            .await;
        if let Err(error) = reply
            && !matches!(error, CodexError::Unanswered { .. })
        {
            return Err(error);
        }
        // A hook can still refuse a steer after the RPC named the right turn.
        let turn = pending
            .confirm(
                &send.connection,
                &send.thread_id,
                Some(&send.targeted_turn_id),
            )
            .await
            .ok_or_else(|| receipt::unconfirmed(TURN_STEER_METHOD))?;
        return Ok(CodexSteerAcknowledgment {
            targeted_turn_id: send.targeted_turn_id,
            acknowledged_turn_id: Some(turn),
        });
    }
    let _payer = match &send.helper {
        Some(helper) => Some(helper.prepare(&send, inbound).await?),
        None => None,
    };
    let verify = || {
        if let Some(helper) = &send.helper {
            helper.verify(&send, inbound)?;
        }
        if input.grants.iter().all(&send.recipient) {
            Ok(())
        } else {
            Err(CodexError::TurnWithdrawn {
                run_id: send.run_id,
            })
        }
    };
    let reply = if input.grants.is_empty() && send.helper.is_none() {
        send.connection.request(TURN_STEER_METHOD, &params).await
    } else {
        crate::transport::connection::CodexRequests::checked(&send.connection, &verify)
            .request(TURN_STEER_METHOD, &params)
            .await
    };
    let acknowledged = reply.as_deref().ok().and_then(read_steered_turn_id);
    drop(send.answered);
    drop(reply?);
    Ok(CodexSteerAcknowledgment {
        targeted_turn_id: send.targeted_turn_id,
        acknowledged_turn_id: acknowledged,
    })
}

// A steer's failed send as the driver reports it: a refusal because its turn had ended or is not
// one a steer reaches fails with `SteerTurnEnded`, and one past Codex's input limit is refused.
fn read_steer_failure(run_id: RunId, error: CodexError) -> DriverError {
    if is_steer_turn_gone(&error) {
        return SteerTurnEndedError { run_id }.into();
    }
    message_too_large_refusal(&error).map_or_else(|| error.into(), DriverError::from)
}

// Each prompt's refusal in order, the opening's first: the words of every handler that ran on it
// where one blocked or stopped it, `None` where all let it through. Codex reports one run per
// handler for every prompt, in the handlers' configured order, and a handler's run id is the same
// on every prompt, so a run id the current prompt already holds starts the next prompt.
fn read_refused_prompt_words(hook_runs: &[CodexPromptHookRun]) -> Vec<Option<String>> {
    let mut prompts: Vec<Vec<&CodexPromptHookRun>> = Vec::new();
    for hook_run in hook_runs {
        match prompts.last_mut() {
            Some(prompt) if prompt.iter().all(|held| held.run_id != hook_run.run_id) => {
                prompt.push(hook_run);
            }
            _ => prompts.push(vec![hook_run]),
        }
    }
    prompts
        .into_iter()
        .map(|prompt| {
            prompt
                .iter()
                .any(|hook_run| hook_run.is_blocked || hook_run.is_stopped)
                .then(|| {
                    prompt
                        .iter()
                        .flat_map(|hook_run| &hook_run.words)
                        .map(String::as_str)
                        .collect::<Vec<_>>()
                        .join("\n")
                })
        })
        .collect()
}

// Codex refuses a steer whose turn ended before it arrived, and the turn's end reaches the daemon
// ahead of that answer, so the refused message waits for the run's next turn.
fn is_steer_turn_gone(error: &CodexError) -> bool {
    matches!(
        error,
        CodexError::ProviderRequest { message, .. }
            if CODEX_STEER_TURN_GONE_MESSAGES
                .iter()
                .any(|refusal| message.contains(refusal))
    )
}

#[cfg(test)]
mod tests;
