//! The seam between a Claude session and the live process that runs it: what the session's modules
//! write to the process and how each write settles. The process side owns the input writer, the
//! control table and the output reader, and hands each request the process sends to the session's
//! task by value.

use std::sync::Arc;

use futures::future::BoxFuture;
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_platforms::PinnedProcess;
use sidekicks_provider::driver::error_causes::ProviderFailureWords;

use crate::session::errors::ClaudeSessionError;
use crate::session::transport::control::{
    ClaudeControlRequest, ClaudeControlSubtype, ClaudeThinkingDisplay,
};
use crate::session::transport::inbound::{
    ClaudeControlAnswer, ClaudeInboundAnswer, ClaudeInboundRequestId,
};
use crate::session::transport::user_message::{ClaudeUserFrame, ClaudeWriteAttempt};

/// Whether the original control target still owns the request at the pipe.
pub(crate) type ClaudeControlGuard = Arc<dyn Fn() -> bool + Send + Sync>;

/// One live Claude Code process, past its `initialize` exchange, as a session writes to it.
#[cfg_attr(test, mockall::automock)]
pub(crate) trait ClaudeProcessChannel: Send + Sync {
    /// The process held for the command channel, where a live child owns one.
    fn pinned_process(&self) -> Option<PinnedProcess> {
        None
    }

    /// The pinned guest launch key when the distribution holds the process.
    fn guest_key(&self) -> Option<uuid::Uuid> {
        None
    }

    /// Sends one control request and settles on its answer. A request that passes its deadline,
    /// or whose caller stops waiting, is also withdrawn with `control_cancel_request`, queued on
    /// the input writer without waiting. Fails with `Unavailable` when the process had already
    /// exited, `InputUnwritable` when the write failed before its first byte, `Unanswered` once
    /// anything was written and no answer came (its deadline, the process's exit, a write cut
    /// short), and `ControlRequestRefused` when Claude Code refused it.
    fn send_control_request(
        &self,
        request: ClaudeControlRequest,
    ) -> BoxFuture<'_, Result<ClaudeControlAnswer, ClaudeSessionError>> {
        self.send_control_request_if(request, None, None)
    }

    /// A delayed control must still belong to its original target. A withdrawn
    /// line fails as an unsent write, never as a provider refusal. An interrupt
    /// shares one `answer_by` deadline across its prerequisites, write and reply.
    fn send_control_request_if(
        &self,
        request: ClaudeControlRequest,
        current: Option<ClaudeControlGuard>,
        answer_by: Option<tokio::time::Instant>,
    ) -> BoxFuture<'_, Result<ClaudeControlAnswer, ClaudeSessionError>>;

    /// Answers one request the process sent, under its own id, with a success payload
    /// or a native error. Skip an answer withdrawn while queued and report an uncertain delivery
    /// if the request was withdrawn during a write.
    fn answer_inbound_request(
        &self,
        request_id: ClaudeInboundRequestId,
        answer: ClaudeInboundAnswer,
    ) -> BoxFuture<'_, ClaudeWriteAttempt>;

    /// Writes one user message line, reporting how far the write got.
    fn write_user_frame(&self, frame: ClaudeUserFrame) -> BoxFuture<'_, ClaudeWriteAttempt>;

    /// Stops the process as the system stops a child, ending a running turn without answering
    /// what is queued, and settles once it exited.
    fn terminate(&self) -> BoxFuture<'_, ()>;

    /// Closes the process as a session closes: its input ends, so Claude Code finishes writing its
    /// conversation, and it is stopped once the request deadline passes; settles once it exited.
    fn close(&self) -> BoxFuture<'_, ()>;
}

/// Request summaries without setting a thinking budget. Only a missing display control
/// can be skipped. Other failures still need the caller's normal recovery.
pub(crate) async fn request_thinking_summaries(
    channel: &dyn ClaudeProcessChannel,
) -> Result<(), ClaudeSessionError> {
    match channel
        .send_control_request(ClaudeControlRequest::SetMaxThinkingTokens {
            thinking_display: ClaudeThinkingDisplay::Summarized,
        })
        .await
    {
        Ok(_) => Ok(()),
        Err(error)
            if error.unsupported_control() == Some(ClaudeControlSubtype::SetMaxThinkingTokens) =>
        {
            Ok(())
        }
        Err(error) => Err(error),
    }
}

/// Ask Claude Code to move to `model`. Only a supported control can reject the model itself.
pub(crate) async fn set_claude_model(
    channel: &dyn ClaudeProcessChannel,
    agent_id: AgentId,
    model: &str,
) -> Result<(), ClaudeSessionError> {
    match channel
        .send_control_request(ClaudeControlRequest::SetModel {
            model: model.to_owned(),
        })
        .await
    {
        Ok(_) => Ok(()),
        Err(error) => {
            // A failed check (including a transient account or network error) says
            // nothing about the model. Only the provider's model verdicts do.
            let ClaudeSessionError::ControlRequestRefused {
                subtype: ClaudeControlSubtype::SetModel,
                provider_error,
                provider_error_code: Some(code),
            } = &error
            else {
                return Err(error);
            };
            if !matches!(
                code.as_str(),
                "not_found"
                    | "catalog_unknown"
                    | "restricted_by_org"
                    | "unavailable_for_account"
                    | "not_offered"
                    | "alias_1m_disabled"
                    | "alias_1m_unsupported"
            ) {
                return Err(error);
            }
            let words = provider_error.clone();
            Err(ClaudeSessionError::ModelNotOffered {
                agent_id,
                model: model.to_owned(),
                cause: ProviderFailureWords::over(&words, error),
            })
        }
    }
}
