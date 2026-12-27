//! An accepted guardian override already lives on the blocked thread. Only an idle
//! conversation needs a turn, with no queued person message or client message id.

use std::sync::Arc;

use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_provider::driver::run_control::{DaemonTurnBinding, approval_retry_message};
use sidekicks_provider::driver::session_control::ProviderSessionHandle;
use tokio_util::sync::CancellationToken;

use super::record::{CodexTurnBegin, CodexTurnKind, CodexTurnRequest};
use super::{CODEX_TURN_START_TIMEOUT, CodexRunStart};
use crate::run::routes::CodexRunBinding;
use crate::run::turn_end_waiters::CodexTurnEndDeadline;
use crate::service::supervisor::CodexService;
use crate::session::controls::{IdleApproval, IdleConversation};
use crate::session::errors::CodexError;
use crate::session::inbound::CodexSessionInboundSender;
use crate::session::slots::no_live_session_refusal;
use crate::session::state::{CodexSessionRecord, CodexTurnMessage};

impl CodexRunStart {
    /// Start the approved agent's turn on the live binding. A lost admission, refused
    /// start or uncertain receipt has the same effect on the run as any other opening.
    pub(crate) async fn start_approved_turn(
        self: &Arc<Self>,
        run_id: RunId,
        binding: &DaemonTurnBinding,
        target: Arc<IdleApproval>,
        agent_opening: Option<Arc<ProviderSessionHandle>>,
    ) -> Result<(), CodexError> {
        let route = CodexRunBinding {
            session_id: target.conversation.session_id,
            binding_id: binding.binding_id.clone(),
            agent_id: binding.agent_id,
            step_bound: binding.step_bound,
        };
        let turn = CodexTurnRequest {
            held_target: None,
            messages: vec![CodexTurnMessage {
                text: target.words()?,
                skills: Vec::new(),
                attachments: Vec::new(),
            }],
            client_message_ids: Vec::new(),
            model: None,
            larger_window: None,
            effort: None,
            output_speed: None,
            output_speed_for_turn: None,
            output_schema: None,
        };
        let inbound = target.conversation.inbound.clone();
        let begin = CodexTurnBegin {
            grants: Vec::new(),
            peer_guard: None,
            approval: Some(target),
            agent_opening,
            delivery: Some(binding.delivery.clone()),
            run_id,
            binding_id: binding.binding_id.clone(),
            turn: CodexTurnKind::Message(turn),
            withdrawn: CancellationToken::new(),
        };
        self.withdrawable(
            inbound,
            begin,
            CodexTurnEndDeadline::new(CODEX_TURN_START_TIMEOUT),
            Some(route),
        )
        .await
    }
}

impl IdleApproval {
    /// Use only the exact action Codex accepted. The reviewer still controls the retry.
    /// A missing action cannot supply a prompt.
    pub(crate) fn words(&self) -> Result<String, CodexError> {
        let action = self
            .event
            .get("action")
            .filter(|action| action.is_object())
            .ok_or_else(|| CodexError::Transport {
                detail: "The approved action was not recorded.".to_owned(),
                cause: None,
            })?;
        Ok(approval_retry_message(&action.to_string()))
    }

    pub(super) fn check_idle_lead(&self, record: &CodexSessionRecord) -> Result<(), CodexError> {
        self.conversation.verify(
            &record.inbound,
            &record.service,
            &record.thread_id,
            &record.provider_account_id,
        )?;
        if self.conversation.thread_id != record.thread_id
            || self.conversation.parent_run_id.is_some()
            || record.running_posture() != self.conversation.posture
        {
            return Err(no_live_session_refusal(self.conversation.session_id));
        }
        if record.is_turn_in_flight(None)
            || record.owed_continuation.is_some()
            || record.settled_turn_ids.back() != self.conversation.last_turn_id.as_ref()
        {
            return Err(CodexError::SessionTurnInFlight {
                session_id: self.conversation.session_id,
            });
        }
        Ok(())
    }
}

impl IdleConversation {
    /// No direct start follows a replaced conversation, payer, login or socket.
    pub(crate) fn verify(
        &self,
        inbound: &CodexSessionInboundSender,
        service: &CodexService,
        root: &str,
        account: &ProviderAccountId,
    ) -> Result<(), CodexError> {
        if !self.inbound.same_receiver(inbound)
            || self.root_thread_id != root
            || self.provider_account_id != *account
            || !service.serves_account_on(account, &self.connection)
            || !service.registered_on(inbound, root)
            || !service.registered_on(inbound, &self.thread_id)
        {
            return Err(no_live_session_refusal(self.session_id));
        }
        self.hook_admission.verify(service)
    }
}
