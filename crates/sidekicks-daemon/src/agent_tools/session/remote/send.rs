//! Authorize at the original session tool, never by trusting a sender label.
use sidekicks_agent::tools::session::errors::computer_offline;
use sidekicks_agent::tools::session::send::SessionSendArguments;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::peer::send::{PeerMessage, PeerRoute};
use sidekicks_contracts::session::peer::start::PeerOpening;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::callback_tool::CallbackToolInvocation;
use sidekicks_session::messaging::waits::WaitTarget;
use std::sync::Arc;

use super::super::{
    SessionDirectoryEntry, SessionDirectoryListing, acting_level, send::send_error, settle_action,
};
use super::{AgentToolError, Endpoint, RemoteGrant, SessionToolExecutor, ToolResult};
use crate::orchestration::session_directory::reported::scoped_id;
use crate::orchestration::session_messages::peers::{Submission, digest};

/// One recipient already selected by id on its verified computer.
pub(super) struct PeerPrompt {
    pub(super) endpoint: Endpoint,
    pub(super) grant: RemoteGrant,
    pub(super) route: PeerRoute,
    pub(super) name: String,
    pub(super) digest: String,
    pub(super) body: FreeFormText<{ usize::MAX }>,
    pub(super) files: Vec<FilesystemPath>,
    pub(super) wait: bool,
    pub(super) opening: Option<PeerOpening>,
}

impl SessionToolExecutor {
    /// A repeated provider operation reads only its own receipt, even if a
    /// different computer now advertises a session by the same name.
    pub(in crate::agent_tools::session) async fn send_elsewhere(
        &self,
        call: &CallbackToolInvocation,
        listing: &SessionDirectoryListing,
        request: &SessionSendArguments,
    ) -> ToolResult<Option<String>> {
        let messages = Arc::clone(&self.actions.messages);
        if messages.peers.get().is_none() {
            return Ok(None);
        }
        acting_level(call)?;
        let hash = digest(request).map_err(send_error)?;
        let message_id = message_id(call)?;
        if let Some(result) = messages
            .previous_submission(call.session_id, message_id, &hash)
            .await
            .map_err(send_error)?
        {
            return Ok(Some(result));
        }
        let Some(destination) = self
            .reports(call)
            .await?
            .destination(listing, &request.to)?
        else {
            return Ok(None);
        };
        let row = destination.session;
        let route = PeerRoute {
            message_id,
            source: call.session_id,
            target: row.target,
        };
        let files = self
            .message_files(call, request.files.clone().unwrap_or_default())
            .await?;
        self.send_to_peer(
            call,
            listing,
            PeerPrompt {
                endpoint: destination.endpoint,
                grant: destination.grant,
                route,
                name: row.line.name,
                digest: hash,
                body: request.message.clone(),
                files,
                wait: request.wait.unwrap_or_default(),
                opening: None,
            },
        )
        .await
        .map(Some)
    }

    /// Admit either an ordinary message or a new session's first message on the same route.
    pub(super) async fn send_to_peer(
        &self,
        call: &CallbackToolInvocation,
        listing: &SessionDirectoryListing,
        prompt: PeerPrompt,
    ) -> ToolResult {
        let PeerPrompt {
            endpoint,
            grant,
            route,
            name,
            digest,
            body,
            files,
            wait,
            opening,
        } = prompt;
        let mode = acting_level(call)?;
        let messages = Arc::clone(&self.actions.messages);
        let message_id = route.message_id;
        let target = scoped_id(&endpoint.machine, endpoint.key, route.target.session_id);
        let started = opening.is_some();
        let message = PeerMessage {
            route,
            name: listing
                .caller(call)
                .map_or_else(|| call.session_id.to_string(), SessionDirectoryEntry::label),
            mode,
            body,
            opening,
            files: Vec::new(),
            hop_chain: Vec::new(),
        };
        let run = call.terminal.is_none().then_some(call.run_id);
        let reply_id = QueueItemId::try_from(mint_uuid_v7()).expect("minted reply id");
        let mut ticket = if wait {
            Some(
                self.begin_wait(
                    call,
                    &[WaitTarget {
                        caller_run: run,
                        wake_id: reply_id,
                        session_id: target,
                        name: name.clone(),
                        terminal_provider: None,
                        message_id: Some(message_id),
                        started,
                        remote: None,
                        result: None,
                    }],
                )
                .await?,
            )
        } else {
            None
        };
        let result = if endpoint.reachable {
            format!("Message queued for {name} on {}.", endpoint.name)
        } else {
            computer_offline(&name, &endpoint.name)
        };
        let alias = alias(call, listing)?;
        let submission = Submission {
            alias,
            endpoint,
            grant,
            message,
            files,
            digest,
            reply_id,
            target,
            name,
            run,
            tool: call.tool_call_id.clone(),
            terminal: call.terminal.clone(),
            terminal_conversation: call.terminal.as_ref().and_then(|_| {
                listing
                    .caller(call)
                    .filter(|e| e.reference() == Some(call.session_id))
                    .and_then(SessionDirectoryEntry::native_id)
                    .map(str::to_owned)
            }),
            wait: ticket
                .as_mut()
                .and_then(|held| held.ticket.registration.take()),
        };
        settle_action(call, move |cancel| async move {
            messages
                .admit_outbound(submission, cancel)
                .await
                .map_err(send_error)
        })
        .await?;
        if let Some(ticket) = ticket {
            return self.wait_answer(ticket).await;
        }
        Ok(result)
    }
}

/// A terminal alias shares the app session's purge and delivery hold.
pub(super) fn alias(
    call: &CallbackToolInvocation,
    listing: &SessionDirectoryListing,
) -> ToolResult<Option<SessionId>> {
    listing
        .caller(call)
        .filter(|e| {
            call.terminal.is_some() && e.has_record && e.reference() == Some(call.session_id)
        })
        .map(SessionDirectoryEntry::hosted_id)
        .transpose()
}

// The terminal bridge mints a run for each connection. Only the registered
// conversation and the provider's tool id survive a repeat of that call.
pub(super) fn message_id(call: &CallbackToolInvocation) -> ToolResult<QueueItemId> {
    if let Some(terminal) = &call.terminal {
        return Ok(
            crate::orchestration::session_messages::peers::terminal_message_id(
                &terminal.provider,
                call.session_id,
                &call.tool_call_id,
            ),
        );
    }
    if let Some(key) = call
        .standing
        .as_ref()
        .and_then(|s| s.native_request_key.as_ref())
    {
        return QueueItemId::new(key.as_str()).map_err(AgentToolError::failed);
    }
    // The transport request number can name a different call on a new link.
    Ok(QueueItemId::try_from(mint_uuid_v7()).expect("minted delivery id"))
}
