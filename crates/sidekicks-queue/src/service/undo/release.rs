//! The release of an undo's hold on a session's lead: the edited message sent under the undo's
//! key ahead of every send held meanwhile, then the hold let go as every hold on the lead is.

use std::error::Error;

use sidekicks_contracts::run::queue::{
    AgentQueueItemCreateRequest, AgentQueueItemCreateResponse, QueueItemId,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::restore::SessionRestoreResend;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_ipc::redaction::RedactedError;
use sidekicks_session::checkpoints::resends::{is_resend_returned, refuse_resend_statement};
use sidekicks_session::queue_store::{QueueItemRecord, RecordedQueueItemState};
use sidekicks_store::database::connection::read_pool::ReadLength;

use super::UndoHold;
use crate::delivery::LeadHoldId;
use crate::error::QueueError;
use crate::read;
use crate::service::RunQueue;

impl RunQueue {
    /// Lets go the undo's `hold`. With `resend`, the edited message is first sent from `device_id`
    /// as any send is, under the undo's key, so a repeated undo sends it once, and placed ahead of
    /// every lead message waiting for its run; a key whose edited message a start put back into the
    /// draft sends nothing, the draft holding the words. Once the session's last hold lets go, the
    /// lead's next turn is opened once, as a send would open it, for the run its first waiting
    /// message waits for: the resend, then the sends held meanwhile in the order they were
    /// recorded. A run that reads its opening later (a queued or interrupted run's start, a paused
    /// one's resume) has the resend reserved as that opening, so no reorder or `Send now` meanwhile
    /// puts another message ahead of it; a resume that does not go drops the reservation while it
    /// still names this resend. Then each run whose resume the session's holds held back is resumed
    /// once, in the order the resumes came, at its version read then, while it is still pausing or
    /// paused; one the undo moved on is dropped. The hold is let go and the turn opened whatever
    /// the resend answered, on a task of the queue's own, so a caller that goes away meanwhile
    /// still lets it go. A later lead failure cannot undo an admitted send.
    pub async fn release_undo_hold(
        &self,
        hold: UndoHold,
        resend: Option<SessionRestoreResend>,
        device_id: DeviceId,
    ) -> Result<(), QueueError> {
        let (session_id, undo_key, hold_id) = hold.take();
        let queue = self
            .this
            .upgrade()
            .expect("the queue lives while a call of it runs");
        let released = self.releases.spawn(async move {
            queue
                .let_go_undo_hold(
                    session_id,
                    undo_key,
                    hold_id,
                    resend.map(|resend| (resend, device_id)),
                )
                .await
        });
        match released.await {
            Ok(released) => released,
            // The tracker never aborts its tasks, and the runtime's shutdown drops this call with
            // them, so only a panic ends one early.
            Err(error) => std::panic::resume_unwind(error.into_panic()),
        }
    }

    // Lets go the hold `hold_id` the undo `undo_key` took on `session_id` as `release_undo_hold`
    // says, with `resend` sent from its device first under that key, unless a start put the key's
    // edited message back into the draft, which then holds the words and nothing is sent.
    pub(super) async fn let_go_undo_hold(
        &self,
        session_id: SessionId,
        undo_key: ClientUuid,
        hold_id: LeadHoldId,
        resend: Option<(SessionRestoreResend, DeviceId)>,
    ) -> Result<(), QueueError> {
        let mut first_failure = None;
        let mut resolved = false;
        let resend = match resend {
            Some(resend) => {
                let key = undo_key.clone();
                match self
                    .pool
                    .read(ReadLength::Short, move |reader| {
                        Ok::<_, QueueError>(is_resend_returned(reader, session_id, &key)?)
                    })
                    .await
                {
                    Ok(false) => Some(resend),
                    Ok(true) => {
                        resolved = true;
                        None
                    }
                    Err(error) => {
                        first_failure = Some(error);
                        None
                    }
                }
            }
            None => None,
        };
        let mut queued = None;
        if let Some((resend, device_id)) = resend {
            let request = AgentQueueItemCreateRequest {
                session_id,
                retry_turn: None,
                first_send: None,
                to: None,
                mentions: resend.mentions.clone(),
                workspace_id: None,
                client_idempotency_key: undo_key.clone(),
                content: resend.content.clone(),
                file_mentions: resend.file_mentions.clone(),
                agents: Vec::new(),
                attachments: resend.attachments.clone(),
                skills: resend.skills.clone(),
                replaces_queue_item_id: None,
                answers_question_id: None,
                picked_labels: None,
                output_speed_for_turn: resend.output_speed_for_turn.clone(),
            };
            match self
                .create_message(request, device_id.clone(), Some(&resend))
                .await
            {
                Ok(response) => {
                    resolved = true;
                    if let AgentQueueItemCreateResponse::Queued { queue_item_id, .. } = response {
                        queued = Some((queue_item_id, device_id));
                    }
                }
                Err(error) => {
                    let failure = super::order::resend_failure(&error);
                    if let Err(write) = self
                        .save_restore(refuse_resend_statement(session_id, &undo_key, &failure))
                        .await
                    {
                        tracing::warn!(
                            %session_id,
                            error = &RedactedError::new(&write) as &(dyn Error + 'static),
                            "saving the resend refusal with the final receipt"
                        );
                    }
                    first_failure = Some(error);
                }
            }
        }
        let queue_hold = self.session_lock.hold_session(session_id).await;
        let mut resent = None;
        // A dropped hold or an edit returned to the draft has no opening to reserve.
        if let Some((item_id, device)) = queued {
            match self
                .resend_opening(session_id, &undo_key, item_id, &device)
                .await
            {
                Ok(opening) => resent = opening,
                Err(error) => first_failure = Some(error),
            }
        }
        let released = self.release_lead(queue_hold, hold_id, resent).await;
        let result = first_failure.map_or(released, Err);
        if resolved && let Err(error) = &result {
            tracing::error!(
                %session_id,
                error = &RedactedError::new(error) as &(dyn Error + 'static),
                "the lead could not continue after the undo edit was settled"
            );
            return Ok(());
        }
        result
    }

    // The send transaction put the edit first. Only reserve a later opening if the
    // same message still waits under this hold, including on a lost-reply retry.
    async fn resend_opening(
        &self,
        session_id: SessionId,
        undo_key: &ClientUuid,
        item_id: QueueItemId,
        device: &DeviceId,
    ) -> Result<Option<QueueItemRecord>, QueueError> {
        let Some(resent) = read::item::<QueueError>(&self.pool, item_id).await? else {
            return Ok(None);
        };
        if resent.session_id != session_id
            || resent
                .client_idempotency_key
                .as_ref()
                .map(ClientUuid::receipt_key)
                != Some(undo_key.receipt_key())
            || resent.device_id.as_ref() != Some(device)
            || resent.child_handle.is_some()
            || resent.body.as_message().is_none()
        {
            return Err(crate::refusals::queue_item_not_found(item_id).into());
        }
        Ok((resent.state == RecordedQueueItemState::Queued
            && resent.target_run_id.is_some()
            && !self.delivery.is_handed(&resent.id))
        .then_some(resent))
    }
}
