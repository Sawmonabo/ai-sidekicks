//! A native approval cannot substitute input. Decline the original, then send the edit
//! through the turn's steer queue. Only an acknowledged steer can authorize a later ask.

use serde_json::{Map, Value, json};
use sidekicks_contracts::approval::ApprovalRequestId;
use sidekicks_contracts::canonical_json::digest_canonical_json;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::port::permission_ask::{
    ProviderAskAction, ProviderPermissionAnswer, request_edited_call,
};
use sidekicks_provider::record_readers::read_non_empty_string;
use sidekicks_std::mutex_lock::lock;

use super::{CodexAskHandOff, CodexHeldApproval};
use crate::attachments::compose_codex_text_input;
use crate::run::steer::steer_codex_run;
use crate::session::errors::CodexError;
use crate::session::inbound::CodexSessionInboundSender;
use crate::session::state::CodexSteerContent;

/// The approved subject within its original execution context, scoped to a session and turn.
#[derive(PartialEq, Eq, Hash)]
pub(super) struct CorrectionKey {
    run: RunId,
    context: Sha256Hex,
    subject: String,
}

/// Compare execution inputs, excluding the command or destination the person changed.
/// Without a reliable identity the steer can still explain the edit, but the next ask
/// goes through ordinary approval.
pub(super) fn correction_context(
    action: &ProviderAskAction,
    params: &Map<String, Value>,
    patch: Option<&Sha256Hex>,
) -> Option<Sha256Hex> {
    let thread = read_non_empty_string(params, "threadId")?;
    let context = match action {
        ProviderAskAction::Command { command, .. } => {
            let raw = read_non_empty_string(params, "command")?;
            let wrapper = if raw == command {
                Vec::new()
            } else {
                let mut words = shlex::split(raw)?;
                if words.pop()?.as_str() != command {
                    return None;
                }
                words
            };
            json!([
                "command",
                thread,
                wrapper,
                params.get("kind"),
                params.get("approvalId"),
                params.get("environmentId"),
                params.get("cwd"),
                params.get("additionalPermissions"),
                params.get("networkApprovalContext")
            ])
        }
        ProviderAskAction::FileChange { .. } => {
            json!(["fileChange", thread, params.get("grantRoot"), patch?])
        }
        ProviderAskAction::CommandInput { .. }
        | ProviderAskAction::FileRead { .. }
        | ProviderAskAction::Search { .. }
        | ProviderAskAction::Network { .. }
        | ProviderAskAction::Tool { .. } => return None,
    };
    digest_canonical_json(&context).ok()
}

impl CodexHeldApproval {
    fn correction_key(&self, subject: &str) -> Option<CorrectionKey> {
        Some(CorrectionKey {
            run: self.run_id,
            context: self.context.clone()?,
            subject: subject.to_owned(),
        })
    }
}

impl CodexAskHandOff {
    /// Consume one permission only after Codex admitted this exact follow-up.
    pub(super) fn take_correction(
        &self,
        session: SessionId,
        held: &CodexHeldApproval,
    ) -> Option<ApprovalRequestId> {
        let key = held.correction_key(held.action.corrected_subject()?)?;
        lock(&self.state)
            .corrections
            .get_mut(&session)?
            .get_mut(held.turn_id.as_ref()?)?
            .remove(&key)
    }

    /// The original decline has already gone out. A missing turn or failed steer cannot
    /// authorize the replacement, and must not cause another send of the original answer.
    pub(super) async fn steer_after_answer(
        &self,
        inbound: &CodexSessionInboundSender,
        session: SessionId,
        held: &CodexHeldApproval,
        answer: &ProviderPermissionAnswer,
    ) -> Result<(), DriverError> {
        let (text, content, permission) = match answer {
            ProviderPermissionAnswer::Refuse {
                reason: Some(reason),
                ..
            } if !reason.trim().is_empty() => {
                (reason.clone(), CodexSteerContent::DeclineFollowUp, None)
            }
            ProviderPermissionAnswer::Allow {
                correction: Some(edit),
                ..
            } => {
                let permission = held
                    .correction_key(&edit.edited_action)
                    .map(|key| (key, edit.approval_request_id));
                let text = if permission.is_none() {
                    request_edited_call(&edit.edited_action)
                } else if matches!(held.action, ProviderAskAction::Command { .. }) {
                    format!(
                        "The person changed this command before approving it. Run this instead: {}",
                        edit.edited_action
                    )
                } else {
                    format!(
                        "The person changed this path before approving it. Use this path instead: {}",
                        edit.edited_action
                    )
                };
                (text, CodexSteerContent::Correction, permission)
            }
            ProviderPermissionAnswer::Allow { .. } | ProviderPermissionAnswer::Refuse { .. } => {
                return Ok(());
            }
        };
        let turn = held.turn_id.as_ref().ok_or_else(missing_turn)?;
        if permission.is_some() {
            // Turn cleanup must be able to retire the destination during the write.
            lock(&self.state)
                .corrections
                .entry(session)
                .or_default()
                .entry(turn.clone())
                .or_default();
        }
        let message_id =
            QueueItemId::try_from(mint_uuid_v7()).expect("a minted UUID is a queue item id");
        let input = async { Ok(vec![compose_codex_text_input(text)]) };
        let reply = steer_codex_run(
            inbound,
            held.run_id,
            Some(crate::intervention::CodexSteerTarget::Turn(turn.clone())),
            message_id,
            content,
            input,
        )
        .await?;
        if reply.targeted_turn_id != *turn || reply.acknowledged_turn_id.as_ref() != Some(turn) {
            return Err(missing_turn().into());
        }
        if let Some((key, id)) = permission
            && let Some(corrections) = lock(&self.state)
                .corrections
                .get_mut(&session)
                .and_then(|turns| turns.get_mut(turn))
        {
            corrections.insert(key, id);
        }
        Ok(())
    }
}

pub(super) fn missing_turn() -> CodexError {
    CodexError::Transport {
        detail: "Codex did not confirm the follow-up on the original turn.".to_owned(),
        cause: None,
    }
}
