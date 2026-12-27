//! Recheck an explicit response on the same lead and login as the offered action.

use super::live::LiveUsage;
use crate::transport::connection::CODEX_REQUEST_TIMEOUT;
use sidekicks_contracts::session::controls::events::usage::LowerCreditChoice;
use sidekicks_contracts::session::controls::methods::{
    SessionUsageAnswer, SessionUsageAnswerRequest,
};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::port::run_host::{UsageLead, UsageWrite};
use tokio::time::Instant;

use crate::capabilities::RESERVE_MODEL;
use crate::lifecycle::{CodexDriver, CodexDriverParts};
use crate::session::errors::CodexError;
use crate::session::lifecycle_call::CodexLifecycleCall;
use crate::session::state::CodexSessionRecord;

impl CodexDriver {
    /// Serialize a usage action against a turn starting on the same conversation.
    pub(crate) async fn settle_usage_notice(
        &self,
        request: SessionUsageAnswerRequest,
    ) -> Result<bool, DriverError> {
        self.parts()?
            .change_before_turn(request.session_id, |admission, reply| {
                CodexLifecycleCall::AnswerUsage {
                    admission,
                    reply,
                    answer: request.answer.clone(),
                }
            })
            .await
    }
}

impl CodexSessionRecord {
    /// A dismissed card does not release the kept ordinary model. Return false when
    /// this card has already settled or the session has moved on.
    pub(crate) async fn answer_usage(
        &mut self,
        parts: &CodexDriverParts,
        answer: &SessionUsageAnswer,
    ) -> Result<bool, CodexError> {
        let Some(binding_id) = self.binding_id.clone() else {
            return Ok(false);
        };
        if self.is_turn_in_flight(None)
            || self.thread_settings.agent.is_some()
            || !self.service.registered_on(&self.inbound, &self.thread_id)
            || !super::uses_openai_quota(&self.service, &self.thread_id)
        {
            return Ok(false);
        }
        let connection = self.service.connection()?;
        let _payer = self
            .service
            .hold_payer(&self.provider_account_id, &connection)?;
        match answer {
            SessionUsageAnswer::LowerCredit {
                source_digest,
                choice,
            } => {
                let deadline = Instant::now() + CODEX_REQUEST_TIMEOUT;
                let Some(read) = LiveUsage::capture(&self.service, deadline)
                    .await
                    .map_err(CodexError::Driver)?
                else {
                    return Ok(false);
                };
                if read.account.account_id != self.provider_account_id
                    || !std::sync::Arc::ptr_eq(&read.connection, &connection)
                {
                    return Ok(false);
                }
                let source = UsageLead {
                    session_id: self.session_id,
                    binding_id,
                    account: read.account.clone(),
                    offer: Some(source_digest.clone()),
                };
                if *choice == LowerCreditChoice::Switch {
                    return read.accept_offer(self, parts, source, deadline).await;
                }
                let write = UsageWrite::Keep {
                    never_again: *choice == LowerCreditChoice::Never,
                };
                parts
                    .engine
                    .usage_notice(source, Some(write))
                    .await
                    .map(|answer| answer.is_some())
                    .map_err(|error| CodexError::Driver(DriverError::Internal(error)))
            }
            SessionUsageAnswer::Continue {
                account,
                occurrence,
            } => {
                if account.account_id != self.provider_account_id
                    || self.thread_settings.model != RESERVE_MODEL
                {
                    return Ok(false);
                }
                let source = UsageLead {
                    session_id: self.session_id,
                    binding_id,
                    account: account.clone(),
                    offer: None,
                };
                let Some(state) = parts
                    .engine
                    .usage_notice(source.clone(), None)
                    .await
                    .map_err(|error| CodexError::Driver(DriverError::Internal(error)))?
                else {
                    return Ok(false);
                };
                let Some(mut notice) = state.notice.filter(|notice| {
                    &notice.account == account
                        && &notice.occurrence == occurrence
                        && notice.card.as_ref().is_some_and(|card| card.can_continue)
                }) else {
                    return Ok(false);
                };
                if state.selected.model_id.as_str() != RESERVE_MODEL {
                    return Ok(false);
                }
                notice.card = None;
                let write = UsageWrite::Notice {
                    lead_revision: state.lead_revision,
                    notice_revision: state.notice_revision,
                    notice: Box::new(notice),
                    switched: None,
                };
                parts
                    .engine
                    .usage_notice(source, Some(write))
                    .await
                    .map(|answer| answer.is_some())
                    .map_err(|error| CodexError::Driver(DriverError::Internal(error)))
            }
        }
    }
}
