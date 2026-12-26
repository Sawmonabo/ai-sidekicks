//! Wait forms are chosen by the caller's driver. All targets use the same durable store.

use jiff::{SignedDuration, Timestamp, tz::TimeZone};
use sidekicks_agent::tools::session::remind::{SessionRemindArguments, SessionRemindResult};
use sidekicks_agent::tools::session::wait::{SessionWaitArguments, not_waiting_self};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_provider::driver::callback_tool::{CallbackToolInvocation, CallbackToolStanding};
use sidekicks_provider::driver::session_messages::{AwaitedSession, SessionWaitWording};
use sidekicks_session::messaging::waits::WaitTarget;

use super::{
    CallerReference, SessionDirectoryEntry, SessionDirectoryListing, SessionToolExecutor,
    ToolResult, tool_error,
};
use crate::agent_tools::AgentToolError;
use crate::orchestration::session_messages::waits::WaitTicket;

/// Keep the wording and the form of a registered wait on the same calling provider.
pub(super) struct WaitingCall {
    provider: ProviderId,
    pub(super) ticket: WaitTicket,
}

impl SessionDirectoryEntry {
    /// Keep the exact terminal provider, as it may be temporarily absent on restart.
    pub(super) fn wait_target(
        &self,
        call: &CallbackToolInvocation,
        message_id: Option<QueueItemId>,
        started: bool,
    ) -> ToolResult<WaitTarget> {
        Ok(WaitTarget {
            caller_run: call.terminal.is_none().then_some(call.run_id),
            wake_id: QueueItemId::try_from(sidekicks_contracts::wire::id::mint_uuid_v7())
                .expect("a minted wake id"),
            session_id: self.session_id()?,
            name: self.label(),
            terminal_provider: self
                .origin
                .is_typed_in_terminal()
                .then(|| self.provider.clone()),
            message_id,
            started,
        })
    }
}

impl SessionToolExecutor {
    /// Resolve all references before the first wait is registered.
    pub(in crate::agent_tools) async fn wait(
        &self,
        call: &CallbackToolInvocation,
        listing: &SessionDirectoryListing,
        request: SessionWaitArguments,
    ) -> ToolResult {
        let Some(references) = request.sessions else {
            let rows = self
                .actions
                .messages
                .waits
                .waits_of(call.session_id)
                .await
                .map_err(AgentToolError::failed)?;
            let awaited = rows
                .into_iter()
                .map(|row| AwaitedSession {
                    name: row.target.name,
                    since: row
                        .created_at
                        .timestamp()
                        .expect("a stored wait has a time"),
                })
                .collect();
            return self.wait_text(
                &self.actions.tasks.caller_of(call).await?.provider,
                SessionWaitWording::Pending {
                    awaited,
                    now: Timestamp::now(),
                },
            );
        };
        let mut targets = Vec::new();
        for reference in references {
            let entry =
                listing.resolve(call, &reference, CallerReference::Refused(not_waiting_self))?;
            let target = entry.wait_target(call, None, false)?;
            if !targets
                .iter()
                .any(|other: &WaitTarget| other.session_id == target.session_id)
            {
                targets.push(target);
            }
        }
        let waiting = self.begin_wait(call, &targets).await?;
        self.wait_answer(waiting).await
    }

    /// Register before dispatching a waiting send.
    pub(super) async fn begin_wait(
        &self,
        call: &CallbackToolInvocation,
        targets: &[WaitTarget],
    ) -> ToolResult<WaitingCall> {
        let caller = self.actions.tasks.caller_of(call).await?;
        // A standalone wait only reads. A waiting send has already checked its
        // acting level, but either can lose its original caller during lookup.
        if call
            .standing
            .as_ref()
            .is_some_and(|standing| !standing.is_current())
        {
            return Err(AgentToolError::Denied(CallbackToolStanding::REFUSAL.into()));
        }
        let ticket = self
            .actions
            .messages
            .begin_wait(call, caller.wait, targets)
            .await
            .map_err(AgentToolError::failed)?;
        Ok(WaitingCall {
            provider: caller.provider,
            ticket,
        })
    }

    /// A held answer or the provider's request to end the turn.
    pub(super) async fn wait_answer(&self, waiting: WaitingCall) -> ToolResult {
        let words = waiting
            .ticket
            .answer()
            .await
            .map_err(AgentToolError::failed)?;
        self.wait_text(&waiting.provider, words)
    }

    fn wait_text(&self, provider: &ProviderId, words: SessionWaitWording) -> ToolResult {
        let driver = self.providers.lookup(provider).map_err(tool_error)?;
        driver.compose_session_wait_text(words).ok_or_else(|| {
            AgentToolError::failed(std::io::Error::other(
                "the provider did not word its own wait form",
            ))
        })
    }

    /// Set a single note on the shared wall-clock scheduler.
    pub(in crate::agent_tools) async fn remind(
        &self,
        call: &CallbackToolInvocation,
        request: SessionRemindArguments,
        row: Option<&mut sidekicks_contracts::session::tool::SessionToolUpdatedPayload>,
    ) -> ToolResult {
        let due = Timestamp::now() + SignedDuration::from_mins(i64::from(request.delay.minutes()));
        self.actions
            .messages
            .remind(call.session_id, request.note, due)
            .await
            .map_err(AgentToolError::failed)?;
        let at = due.to_zoned(TimeZone::system());
        if let Some(row) = row {
            row.result = Some(format!(
                "Set for {}",
                at.strftime(sidekicks_provider::driver::session_messages::PERSON_CLOCK_TIME_FORMAT)
            ));
        }
        Ok(SessionRemindResult { at }.to_string())
    }
}
