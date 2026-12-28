//! A send, including a new session's first prompt, and a stop scoped to its caller.

use std::sync::Arc;

use sidekicks_agent::tools::session::send::{SessionSendArguments, SessionSendResult};
use sidekicks_agent::tools::session::stop::{
    SessionStopArguments, SessionStopResult, not_stopped_self,
};
use sidekicks_agent::tools::session::wait::not_waiting_self;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::links::SessionLinkKind;
use sidekicks_contracts::session::tool::SessionToolUpdatedPayload;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_platforms::{DistributionPath, PathRules, resolve_path_against};
use sidekicks_provider::driver::callback_tool::{CallbackToolInvocation, CallbackToolSessionLink};
use sidekicks_session::messaging::paused_queue::MessageSource;
use sidekicks_session::messaging::receipts::{self, Destination};
use sidekicks_std::keyed_lock::KeyHold;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_workspace::working_folder::read_working_folder;
use sidekicks_workspace::wsl::{distribution_place, join};

use super::start::Opening;
use super::transcript::{SessionReply, record_result};
use super::{
    CallerReference, Selected, SessionDirectoryEntry, SessionDirectoryListing, SessionToolExecutor,
    ToolResult,
};
use crate::agent_tools::AgentToolError;
use crate::orchestration::session_messages::send::{
    SessionMessageSend, SessionSendAnswer, SessionSendError, ToolSender,
};
use crate::orchestration::session_messages::states::{SendContext, StopOrigins};

/// The same delivery and waiting behavior applies to the first and every later message.
pub(super) struct Prompt<'a> {
    pub(super) hold: KeyHold<'a, QueueItemId>,
    pub(super) digest: String,
    pub(super) body: String,
    pub(super) files: Vec<FilesystemPath>,
    pub(super) wait: bool,
    pub(super) recipient: String,
    pub(super) started: Option<Opening>,
}

/// Only a first attempt can open a transcript row and resolve a destination.
pub(super) enum Submission<'a> {
    Replay(String),
    Submit {
        hold: KeyHold<'a, QueueItemId>,
        digest: String,
        prior: Option<Box<receipts::Submission>>,
    },
}

impl SessionToolExecutor {
    pub(super) async fn submission<'a>(
        &'a self,
        call: &CallbackToolInvocation,
        request: &impl serde::Serialize,
        wait: bool,
        row: &mut Option<SessionToolUpdatedPayload>,
    ) -> ToolResult<Submission<'a>> {
        let opening = row.take();
        super::acting_level(call)?;
        let messages = &self.actions.messages;
        let id = message_id(call)?;
        let hold = messages.submissions.acquire(id).await;
        let digest = crate::orchestration::session_messages::peers::submission_digest(
            call.tool_name.as_str(),
            call.session_id,
            call.terminal.is_none().then_some(call.run_id),
            call.terminal.as_ref().map(|terminal| &terminal.provider),
            request,
        )
        .map_err(send_error)?;
        let prior = messages
            .local_submission(id, call.session_id, &digest)
            .await
            .map_err(send_error)?;
        if let Some(saved) = prior.as_ref().filter(|prior| prior.admitted) {
            return messages
                .replay_tool(id, saved, call, wait)
                .await
                .map(Submission::Replay)
                .map_err(|error| {
                    super::start::prompt_error(saved.created.as_deref(), send_error(error), None)
                });
        }
        if let Some(saved) = &prior
            && saved.created.is_none()
            && let Some(key) = &saved.creation_key
        {
            // A failed checkout may have left a real session. Recover its id
            // before opening a fresh tool row, listing targets or checking files.
            let created = self
                .actions
                .forks
                .creation
                .read_creation(key.clone())
                .await
                .map_err(super::tool_error)?;
            return Err(AgentToolError::Refused(match created {
                Some(session) => format!("Session {} created · First message not sent", session.session_id),
                None => "The previous start could not be confirmed. Check session_list before starting another session.".into(),
            }));
        }
        if prior.is_none()
            && let Some(result) = messages
                .previous_submission(call, id, &digest)
                .await
                .map_err(send_error)?
        {
            return Ok(Submission::Replay(result));
        }
        if let Some(opening) = opening {
            // A send waits for the resolved target before publishing the opening.
            if call.tool_name.as_str() == sidekicks_agent::tools::session::start::DESCRIPTION.name {
                self.write_row(call, opening.clone())
                    .await
                    .map_err(|error| {
                        super::start::prompt_error(
                            prior.as_ref().and_then(|saved| saved.created.as_deref()),
                            AgentToolError::Failed(error),
                            None,
                        )
                    })?;
            }
            *row = Some(opening);
        }
        Ok(Submission::Submit {
            hold,
            digest,
            prior: prior.map(Box::new),
        })
    }

    /// Resolve the other session before reading any file or opening a wait.
    pub(in crate::agent_tools) async fn send(
        &self,
        call: &CallbackToolInvocation,
        request: SessionSendArguments,
        links: &mut Vec<CallbackToolSessionLink>,
        row: &mut Option<SessionToolUpdatedPayload>,
    ) -> ToolResult {
        let wait = request.wait.unwrap_or(false);
        let policy = CallerReference::Refused(if wait {
            not_waiting_self
        } else {
            |name| format!("Not sent: {name} is this session.")
        });
        let (hold, digest, prior) = match self.submission(call, &request, wait, row).await? {
            Submission::Replay(answer) => return Ok(answer),
            Submission::Submit {
                hold,
                digest,
                prior,
            } => (hold, digest, prior),
        };
        let id = *hold.key();
        let listing = &self
            .directory
            .read_entries()
            .await
            .map_err(AgentToolError::failed)?;
        if prior.is_some() {
            return Err(AgentToolError::Refused(
                "This request already belongs to another action.".into(),
            ));
        }
        super::acting_level(call)?;
        let reports = self.reports(call).await?;
        if self.actions.messages.peers.get().is_some()
            && let Some(mut destination) = reports.destination(listing, &request.to)?
        {
            let line = &mut destination.session.line;
            line.name = listing.labels(&reports).label((&line.id, &line.name));
            drop(reports);
            self.address_row(call, row.as_mut(), &line.name).await?;
            return self
                .send_elsewhere(call, listing, request, id, digest, destination)
                .await;
        }
        let target = listing.resolve(&call.session_id, &request.to, policy)?;
        let recipient = listing
            .labels(&reports)
            .label(Selected::Local(target).title());
        drop(reports);
        self.address_row(call, row.as_mut(), &recipient).await?;
        let prompt = Prompt {
            recipient,
            hold,
            digest,
            body: request.message.into_string(),
            files: self
                .message_files(call, request.files.unwrap_or_default())
                .await?,
            wait,
            started: None,
        };
        self.prompt(call, listing, target, prompt, links).await
    }

    /// Register the wait before the first possible reading. A rejected send drops its ticket.
    pub(super) async fn prompt(
        &self,
        call: &CallbackToolInvocation,
        listing: &SessionDirectoryListing,
        target: &SessionDirectoryEntry,
        prompt: Prompt<'_>,
        links: &mut Vec<CallbackToolSessionLink>,
    ) -> ToolResult {
        let target_session_id = target.session_id()?;
        let started = prompt.started.is_some();
        let message_id = *prompt.hold.key();
        let claim = if started {
            receipts::admit_start(message_id, target_session_id, &prompt.digest)
        } else {
            receipts::claim(
                message_id,
                call.session_id,
                &prompt.digest,
                Destination::Send(target_session_id),
            )
        };
        let context = SendContext {
            source: MessageSource::peer(call.session_id, call.terminal.is_some()),
            target_session_id,
            sender_name: listing.sender_label(call),
            // A terminal route can alias a hosted record or be a distinct session.
            // Only this selection knows which id, if any, disambiguates the title.
            target_name: prompt.recipient.clone(),
            selected_conversation: target.reference(),
            is_terminal_target: target.origin.is_typed_in_terminal(),
            terminal_receiver: target.terminal_receiver(),
            run_id: call.terminal.is_none().then_some(call.run_id),
            tool_call_id: Some(call.tool_call_id.clone()),
            waiting: prompt.wait,
            composer_mentions: None,
            composer_attachments: Vec::new(),
        };
        let mut ticket = if prompt.wait {
            Some(
                self.begin_wait(
                    call,
                    &[target.wait_target(call, prompt.recipient, Some(message_id), started)?],
                )
                .await?,
            )
        } else {
            None
        };
        let (checkout, created) = prompt
            .started
            .map_or((None, None), |start| (start.checkout, Some(start.result)));
        let send = SessionMessageSend {
            context,
            message_id,
            claim,
            sender_level: super::acting_level(call)?,
            body: prompt.body,
            files: prompt.files,
        };
        // Once the provider takes the message its receipt must settle even if the
        // caller disappears. Until then, each copy and handoff checks the original grant.
        let messages = Arc::clone(&self.actions.messages);
        let wait = ticket
            .as_mut()
            .and_then(|waiting| waiting.ticket.registration.take());
        let terminal = call.terminal.clone();
        let name = target.label().to_owned();
        // Keep the ticket with the handoff. Even a terminal caller abandoned during
        // delivery can only retire its wait after the receipt has settled.
        let (answer, ticket) = super::settle_action(call, move |cancel| async move {
            let sender = ToolSender {
                terminal,
                cancel,
                checkout,
                wait,
            };
            let answer = messages
                .send(send, Some((&sender, name)))
                .await
                .map_err(send_error)?;
            Ok((answer, ticket))
        })
        .await?;
        drop(prompt.hold);
        let result = match answer {
            SessionSendAnswer::NotSent(words) => return Err(AgentToolError::Refused(words)),
            SessionSendAnswer::State { result, .. } => result,
        };
        if matches!(
            result,
            SessionSendResult::Refused { .. } | SessionSendResult::NotDelivered { .. }
        ) {
            return Err(AgentToolError::Refused(result.to_string()));
        }
        if call.terminal.is_none() && target.has_record && !target.identifies(&call.session_id) {
            links.push(CallbackToolSessionLink {
                source_session_id: call.session_id,
                target_session_id: target.hosted_id()?,
                kind: if started {
                    SessionLinkKind::Started
                } else {
                    SessionLinkKind::Messaged
                },
            });
        }
        if let Some(ticket) = ticket {
            self.wait_answer(ticket).await
        } else if let Some(created) = created {
            Ok(created)
        } else {
            Ok(result.to_string())
        }
    }

    /// Resolve against the sender's own working folder, including the distribution of a guest path.
    pub(super) async fn message_files(
        &self,
        call: &CallbackToolInvocation,
        files: Vec<FilesystemPath>,
    ) -> ToolResult<Vec<FilesystemPath>> {
        if files.is_empty() {
            return Ok(files);
        }
        let session = call.session_id;
        let (folder, place) = match &call.terminal {
            Some(terminal) => (
                Some(terminal.folder.clone()),
                terminal.place.clone().map(Place::Wsl),
            ),
            None => {
                self.pool
                    .read(ReadLength::Short, move |reader| {
                        let folder = read_working_folder(reader, &session)
                            .map_err(AgentToolError::failed)?;
                        Ok::<_, AgentToolError>((folder.working_folder, folder.place))
                    })
                    .await?
            }
        };
        files
            .into_iter()
            .map(|file| {
                let path = file.as_str();
                let folder = || {
                    folder.as_deref().ok_or_else(|| {
                        AgentToolError::Refused(format!("Not sent: {path} needs a working folder."))
                    })
                };
                let absolute = if let Some(distribution) = distribution_place(place.as_ref()) {
                    let linux_path = if PathRules::Posix.is_absolute(path) {
                        path.to_owned()
                    } else {
                        join(place.as_ref(), folder()?, path)
                            .to_string_lossy()
                            .into_owned()
                    };
                    DistributionPath {
                        distro: distribution.distro.as_str().to_owned(),
                        linux_path,
                    }
                    .windows_path()
                    .to_string_lossy()
                    .into_owned()
                } else if PathRules::NATIVE.is_absolute(path) {
                    return Ok(file);
                } else {
                    resolve_path_against(&folder()?.to_string_lossy(), path)
                        .map_err(AgentToolError::failed)?
                };
                FilesystemPath::new(absolute).map_err(AgentToolError::failed)
            })
            .collect()
    }

    /// Stop only a turn started by a message from this caller.
    pub(in crate::agent_tools) async fn stop(
        &self,
        call: &CallbackToolInvocation,
        listing: &SessionDirectoryListing,
        request: SessionStopArguments,
        origins: StopOrigins,
        mut row: Option<&mut SessionToolUpdatedPayload>,
    ) -> ToolResult {
        let reports = self.reports(call).await?;
        let selected = listing.select(
            &reports,
            &call.session_id,
            &request.session,
            CallerReference::Refused(not_stopped_self),
        )?;
        self.address_row(
            call,
            row.as_deref_mut(),
            &listing.labels(&reports).label(selected.title()),
        )
        .await?;
        let reply = match selected {
            Selected::Peer(choice) => choice.stop(call, &origins).await?,
            Selected::Local(other) => {
                drop(reports);
                self.stop_selected(&super::remote::Authority::Tool(call), other, origins)
                    .await?
            }
        };
        if let Some(row) = row {
            record_result(row, &reply.display);
        }
        Ok(reply.words)
    }

    pub(super) async fn stop_selected(
        &self,
        authority: &super::remote::Authority<'_>,
        other: &SessionDirectoryEntry,
        origins: StopOrigins,
    ) -> ToolResult<SessionReply> {
        let messages = Arc::clone(&self.actions.messages);
        let target = other.session_id()?;
        let name = other.label().to_owned();
        authority
            .settle_action(move |cancel| async move {
                let result = messages
                    .stop(target, origins, name, cancel)
                    .await
                    .map_err(send_error)?;
                let display = match &result {
                    SessionStopResult::Stopped { .. } => "Stopped the turn",
                    SessionStopResult::StartedByPerson { .. } => "Couldn't stop a turn you started",
                    SessionStopResult::StartedBySession { .. } => {
                        "Another session started this turn"
                    }
                    SessionStopResult::Idle { .. } => "No turn running",
                };
                Ok(SessionReply {
                    words: result.to_string(),
                    display: display.into(),
                })
            })
            .await
    }
}

pub(super) fn send_error(error: SessionSendError) -> AgentToolError {
    match error {
        SessionSendError::Denied => AgentToolError::Denied(error.to_string()),
        SessionSendError::Refused(words) => AgentToolError::Refused(words),
        SessionSendError::Internal(error) => AgentToolError::Failed(error),
        SessionSendError::Directory(_)
        | SessionSendError::Staging(_)
        | SessionSendError::Provider(_)
        | SessionSendError::Driver(_)
        | SessionSendError::Messaging(_)
        | SessionSendError::Event(_)
        | SessionSendError::Draft(_)
        | SessionSendError::Query(_)
        | SessionSendError::Read(_)
        | SessionSendError::RequestRefresh(_) => AgentToolError::failed(error),
    }
}

// The terminal bridge mints a run for each connection. Only the registered
// conversation and the provider's tool id survive a repeat of that call.
fn message_id(call: &CallbackToolInvocation) -> ToolResult<QueueItemId> {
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
