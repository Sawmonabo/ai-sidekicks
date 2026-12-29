//! How Claude Code says it took or dropped a message the daemon wrote: `command_lifecycle`'s
//! `started` reports it taken under the run it was written for, a terminal drop settles it with no
//! report, and a peer message the receiver's policy refused is published as refused. A message
//! this process wrote lands where Claude Code took it: in its run's open turn, unless it opened
//! that turn, naming where its group begins when it is a member of the command the turn took,
//! else kept for that run's next turn.

use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::run::events::CutGroupStart;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_provider::driver::ports::MessageReceipt;
use sidekicks_provider::port::session_message_reading_publisher::SessionMessageReading;
use sidekicks_provider::run::delivery::InboundDelivery;
use uuid::Uuid;

use super::{ClaudeDeliveryStream, ClaudeSessionStream};
use crate::delivery::run_readings::ClaudeTakenMessage;
use crate::run::prompts::ClaudeTakenPrompt;
use crate::session::transport::declarations::{
    ClaudeCommandDrop, ClaudeCommandLifecycle, ClaudeCommandState,
};

impl ClaudeDeliveryStream {
    // A message Claude Code took off its input reports taken under the run it was written for; one
    // it dropped settles with no report, and a run carried over for it alone ends as its last turn
    // did.
    pub(super) async fn read_command_lifecycle(
        &self,
        session: &ClaudeSessionStream,
        command: &ClaudeCommandLifecycle,
    ) {
        let command_uuid = command.command_uuid.as_str();
        match command.state {
            ClaudeCommandState::Started => {
                self.report_taken(session, command_uuid).await;
            }
            ClaudeCommandState::Dropped(state) => {
                if self
                    .dependencies
                    .hosted
                    .forget_for(session.session_id, command_uuid)
                {
                    if let Some(publisher) = self.dependencies.session_message_readings.port() {
                        let message_id = command_uuid.to_owned();
                        publisher.publish(if state == ClaudeCommandDrop::Refused {
                            SessionMessageReading::Refused {
                                message_id,
                                reason: None,
                                drop_reason: None,
                            }
                        } else {
                            SessionMessageReading::NotDelivered { message_id }
                        });
                    }
                    return;
                }
                session.unmark_now_steer(command_uuid);
                let (message, written_run_id, rollback) = {
                    let mut prompts = session.lock_prompts();
                    let message = prompts.pending_message(session.session_id, command_uuid);
                    let (run, rollback) = prompts.drop_input(session.session_id, command_uuid);
                    (message, run, rollback)
                };
                if let Some(rollback) = rollback {
                    rollback();
                }
                if let (Some(message), Some(listener)) =
                    (message, self.dependencies.message_taken.port())
                {
                    let receipt = match state {
                        ClaudeCommandDrop::Cancelled => MessageReceipt::Returned,
                        ClaudeCommandDrop::Discarded | ClaudeCommandDrop::Refused => {
                            MessageReceipt::Refused
                        }
                    };
                    listener.message_receipt(session.session_id, message, receipt);
                }
                if let Some(run_id) = written_run_id {
                    self.release_carried_turn(session, run_id).await;
                }
            }
            ClaudeCommandState::Completed => {}
        }
    }

    // The transcript records delivery only. It cannot start a turn, answer a
    // request or confirm a resumed process that has not named its conversation.
    pub(super) async fn report_recorded_prompt(&self, session: &ClaudeSessionStream, uuid: Uuid) {
        if sidekicks_std::mutex_lock::lock(&session.resumed_conversation).is_some() {
            return;
        }
        let id = uuid.to_string();
        let taken = session
            .lock_prompts()
            .record_taken(session.session_id, &id, None);
        self.report_receipt(session, &id, taken).await;
    }

    // Only a prompt this session actually wrote can authorize a receipt.
    // Enqueue it before any await and keep the reader free to settle choices.
    pub(super) async fn report_taken(&self, session: &ClaudeSessionStream, uuid: &str) {
        let lead = self
            .dependencies
            .routes
            .lead_run_on(session.session_id)
            .map(|lead| lead.run_id);
        let taken = {
            let unnamed = sidekicks_std::mutex_lock::lock(&session.resumed_conversation).is_some();
            let mut prompts = session.lock_prompts();
            // Unnamed arrivals are drained on exit. The original transcript
            // can still prove these exact ids before their process is forgotten.
            if unnamed && prompts.defer_unnamed_continue(session.session_id, uuid) {
                return;
            }
            prompts.record_taken(session.session_id, uuid, lead)
        };
        self.report_receipt(session, uuid, taken).await;
    }

    async fn report_receipt(
        &self,
        session: &ClaudeSessionStream,
        uuid: &str,
        taken: Option<ClaudeTakenPrompt>,
    ) {
        let Some(taken) = taken else {
            return;
        };
        let Some(message) = taken.message else { return };
        if let Some(listener) = self.dependencies.message_taken.port() {
            listener.message_receipt(
                session.session_id,
                message,
                MessageReceipt::Taken(taken.run_id),
            );
        }
        self.land_taken(session, taken.run_id, uuid, message.item_id)
            .await;
    }

    // Lands, ahead of the frame being read, the messages a continued turn took over from the time
    // no turn of their run was open, in that turn, once its continue settled; one whose run's turn
    // is no longer open waits for the run's next turn.
    pub(super) async fn land_continued(&self, session: &ClaudeSessionStream) {
        session.wait_for_continue().await;
        let landings = {
            let mut readings = session.lock();
            let taken = std::mem::take(&mut readings.continued_landings);
            let turn = readings
                .turn
                .as_ref()
                .and_then(|turn| Some((turn.run_id, turn.binding_id.clone(), turn.turn_number?)));
            let (landed, waiting): (Vec<ClaudeTakenMessage>, _) =
                taken.into_iter().partition(|taken| {
                    turn.as_ref()
                        .is_some_and(|(run_id, _, _)| *run_id == taken.run_id)
                });
            readings.taken_without_turn.extend(waiting);
            match turn {
                Some((_, binding_id, turn_number)) => batch_landings(
                    &binding_id,
                    turn_number,
                    landed.into_iter().map(|taken| taken.message_id).collect(),
                ),
                None => Vec::new(),
            }
        };
        for steered in landings {
            self.send(session, steered, None).await;
        }
    }

    // Lands a message in its run's open, numbered turn unless it opened that turn; with no turn of
    // its run open it waits for the run's next turn. A member of the command the turn took names
    // where its group begins; a steer taken mid-turn is a command of its own, which Claude Code's
    // cut finds exactly.
    async fn land_taken(
        &self,
        session: &ClaudeSessionStream,
        run_id: RunId,
        uuid: &str,
        message_id: QueueItemId,
    ) {
        let landing = {
            let mut readings = session.lock();
            match readings.turn.as_mut().filter(|turn| turn.run_id == run_id) {
                Some(turn) if turn.opening.as_deref() == Some(uuid) => None,
                Some(turn) => {
                    let cut_group_start = turn.take_group_start(message_id);
                    turn.turn_number
                        .map(|turn_number| (turn.binding_id.clone(), turn_number, cut_group_start))
                }
                None => {
                    readings
                        .taken_without_turn
                        .push(ClaudeTakenMessage { run_id, message_id });
                    None
                }
            }
        };
        if let Some((binding_id, turn_number, cut_group_start)) = landing {
            let steered = InboundDelivery::TurnSteered {
                binding_id,
                turn_number,
                message_id,
                cut_group_start,
            };
            self.send(session, steered, None).await;
        }
    }
}

/// The landings in turn `turn_number` of `members`, messages Claude Code took in one batch, which
/// it merged into one command its cut finds only whole: in send order, the first naming no group
/// start and each other naming the first.
pub(super) fn batch_landings(
    binding_id: &RuntimeBindingId,
    turn_number: SafeInt<1>,
    mut members: Vec<QueueItemId>,
) -> Vec<InboundDelivery<'static>> {
    // A queue item's id is minted as the person sends it, so the ids sort in send order.
    members.sort_unstable();
    let first = members.first().copied();
    members
        .into_iter()
        .map(|message_id| InboundDelivery::TurnSteered {
            binding_id: binding_id.clone(),
            turn_number,
            message_id,
            cut_group_start: first
                .filter(|first| *first != message_id)
                .map(|first| CutGroupStart::Message { message_id: first }),
        })
        .collect()
}
