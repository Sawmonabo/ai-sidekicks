//! Questions on non-persistent terminal forks, and terminal turn waits that reopen by
//! transcript id. A wait subscribes to idle notices only while its turn is still running.

use std::path::PathBuf;
use std::sync::Arc;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::ownership::ConversationWriter;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::redaction::scrub_credentials;
use sidekicks_platforms::PathRules;
use sidekicks_platforms::wsl::MAX_FRAME_BYTES;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::{
    StandaloneTerminalActivity, StandaloneTerminalSession,
};
use sidekicks_provider::driver::import::terminal::{
    READ_PAGE_MAX_BYTES, TerminalInput, TerminalInvocation, TerminalPage, TerminalRead,
};
use sidekicks_provider::driver::session_messages::{
    SessionMessageReceipt, SessionWaitEnd, TerminalHandoff, TerminalSessionQueries, TerminalTurn,
    WriterRead, WriterSnapshot, conversation_reference,
};
use sidekicks_provider::outbound_text::{OutboundText, OutboundTextOrigin};
use sidekicks_provider::run::posture::CURATED_CREDENTIAL_POLICY_REF;
use sidekicks_provider::runtime_binding::store::RuntimeBinding;
use tokio_util::sync::CancellationToken;

use super::distribution::terminal_homes;
use super::observer::terminal_change;
use super::{ListPurpose, read_standalone_sessions, registry_environment};
use crate::inbox::deliver::{ClaudeInboxDeliveryError, request_idle_notice};
use crate::inbox::distribution::GuestTerminal;
use crate::inbox::guest::TerminalOperation;
use crate::lifecycle::{ClaudeDriver, internal};
use crate::live_sessions::{ClaudeRegistryHome, TerminalSession, terminal_session};
use crate::session::conversation_file::peer_replies::{
    TerminalReply, distribution::measure, next_append, read_terminal_turn,
};
use crate::session::conversation_file::{
    ClaudeReceipts, find_claude_conversation_file, terminal_input, terminal_page, terminal_receipt,
};
use crate::session::conversation_home::read_claude_conversation_home;
use crate::session::distribution::Request;
use crate::session::process::CLAUDE_OUTPUT_LINE_MAX_BYTES;
use crate::session::rules::deny_list::read_claude_deny_list;
use crate::session::transport::CLAUDE_REQUEST_DEADLINE;
use crate::spawn::launch::ClaudeLaunchError;
use crate::spawn::launch::installed_build::{resolve_claude_build, resolve_guest_build};
use crate::spawn::launch::questions::{QuestionSource, run_question};
use crate::spawn::settings::{
    ClaudePermissionsRequest, ClaudePreApprovals, compose_claude_start_permissions,
};

impl TerminalSessionQueries for ClaudeDriver {
    fn terminal_handoff(&self) -> Option<&dyn TerminalHandoff> {
        Some(self)
    }

    fn conversation_home(&self, binding: &RuntimeBinding) -> Option<PathBuf> {
        match read_claude_conversation_home(&binding.runtime_metadata).ok()? {
            Some(home) => Some(home),
            None => self
                .sources
                .bound_home(&binding.spawn_config.provider_account_id, None)
                .ok(),
        }
    }

    fn observe_writers(
        self: Arc<Self>,
        place: Option<WslPlace>,
        home: PathBuf,
        publish: Arc<dyn Fn(WriterSnapshot) + Send + Sync>,
    ) -> Option<BoxFuture<'static, ()>> {
        Some(Box::pin(self.follow_writers(place, home, publish)))
    }

    fn conversation_writer<'read>(
        &'read self,
        session_id: SessionId,
        binding: &'read RuntimeBinding,
        read: WriterRead,
    ) -> BoxFuture<'read, ConversationWriter> {
        Box::pin(async move {
            match self
                .sources
                .saved_writer(
                    || self.composed_parts().map(|parts| parts.slots()),
                    session_id,
                    binding,
                    read,
                )
                .await
            {
                Ok(writer) => writer,
                Err(error) => {
                    tracing::warn!(%session_id, %error, "could not verify the conversation writer");
                    ConversationWriter::Unverified
                }
            }
        })
    }

    fn ask_terminal_session(
        &self,
        session_id: String,
        question: String,
    ) -> BoxFuture<'_, Result<Option<FreeFormText<{ usize::MAX }>>, DriverError>> {
        async move {
            let target = self
                .terminal_entry(&session_id, None)
                .await?
                .ok_or_else(gone)?;
            let listed = target.listed.ok_or_else(gone)?;
            let folder = listed.folder.ok_or_else(gone)?;
            let sources = &self.sources;
            let (environment, _) = registry_environment(sources, &target.home).await?;
            let config = target.home.config_folder().to_owned();
            let (denies, path_rules, executable) = if let Some(guest) = &target.guest {
                // A fork needs a saved conversation in this exact profile.
                measure(guest, &config, &listed.id)
                    .await
                    .map_err(internal)?
                    .ok_or_else(gone)?;
                let denies: Vec<String> = Request::Deny {
                    working: folder.clone(),
                    config,
                }
                .send(&sources.spawner, &guest.home)
                .await?;
                let executable =
                    resolve_guest_build(&sources.spawner, &guest.home, &environment).await?;
                (denies, PathRules::Posix, executable)
            } else {
                find_claude_conversation_file(&config, &listed.id)
                    .await
                    .map_err(internal)?
                    .ok_or_else(gone)?;
                let settings = sources.read_settings_sources(config, &folder, None).await?;
                let denies = read_claude_deny_list(&settings.sources())
                    .await
                    .map_err(internal)?;
                let executable = resolve_claude_build(
                    &sources.command_search,
                    &sources.home_folder,
                    environment,
                )
                .await?;
                (denies, PathRules::NATIVE, executable)
            };
            let policy = sources
                .execution_postures
                .resolve_credential_policy(CURATED_CREDENTIAL_POLICY_REF)
                .await
                .map_err(internal)?;
            let rules = compose_claude_start_permissions(
                &ClaudePermissionsRequest {
                    credential_deny_paths: target
                        .guest
                        .as_ref()
                        .map_or(&policy.deny_paths, |guest| &guest.home.deny_paths),
                    memory_folders: &[],
                    working_folders: std::slice::from_ref(&folder),
                    session_rules: &[],
                    path_rules,
                    background_work: &sources.background_work,
                    added_folders: &[],
                },
                None,
                None,
                &[],
                ClaudePreApprovals::DenyRulesOnly(&denies),
                None,
            )
            .map_err(internal)?;
            let outcome = run_question(
                &self.launcher,
                &executable,
                QuestionSource::Terminal(&folder),
                Some(listed.id),
                rules,
                &OutboundText {
                    text: question,
                    origin: OutboundTextOrigin::DriverCommand,
                },
                &CancellationToken::new(),
            )
            .await;
            let reply = outcome.reply.map_err(|error| {
                if let ClaudeLaunchError::TurnErrored { text, .. } = error {
                    internal(std::io::Error::other(scrub_credentials(&text)))
                } else {
                    DriverError::from(error)
                }
            })?;
            if reply.refusal.is_some() {
                return Err(internal(std::io::Error::other(
                    "Claude Code could not answer.",
                )));
            }
            Ok(FreeFormText::new(reply.text).ok())
        }
        .boxed()
    }

    fn terminal_message_receipt(
        &self,
        reference: SessionId,
        message: QueueItemId,
        _prompt: bool,
        conversation: String,
        observed: Option<String>,
    ) -> BoxFuture<'_, Result<SessionMessageReceipt, DriverError>> {
        async move {
            // Claude has no intermediate opening receipt. A saved qualified
            // conversation can still supply positive evidence after exit.
            if observed.is_some() {
                return Ok(SessionMessageReceipt::Unconfirmed);
            }
            let homes = terminal_homes(&self.sources).await?;
            let mut target =
                self.terminal_owner(&reference.to_string(), conversation, homes, None)?;
            let registry = self.watch_activity(reference, &mut target).await;
            let folder = target.home.config_folder().to_owned();
            let id = message.to_string();
            let found: std::io::Result<ClaudeReceipts> = if let Some(guest) = &target.guest {
                guest
                    .request(TerminalOperation::Receipt {
                        folder: folder.clone(),
                        session: target.native.clone(),
                        message: id.clone(),
                    })
                    .await
            } else {
                terminal_receipt(&folder, &target.native, id.clone()).await
            };
            let found = match found {
                Ok(found) => found,
                Err(error) => {
                    tracing::warn!(%error, "could not read a terminal transcript for a receipt");
                    return Ok(match registry {
                        Ok(changed) => SessionMessageReceipt::Awaiting(changed),
                        Err(_) => SessionMessageReceipt::Unconfirmed,
                    });
                }
            };
            if found.taken.contains(&id) {
                return Ok(SessionMessageReceipt::Delivered {
                    turn_record: found.openings.get(&id).map(|root| {
                        TerminalTurn::record(
                            crate::DESCRIPTOR.provider_id(),
                            reference,
                            &target.native,
                            root,
                        )
                    }),
                });
            }
            if found.complete
                && matches!(
                    target.listed.as_ref().map(|entry| &entry.activity),
                    Some(StandaloneTerminalActivity::Idle)
                )
            {
                return Ok(SessionMessageReceipt::Absent);
            }
            Ok(SessionMessageReceipt::Awaiting(Box::pin(async move {
                tokio::select! {
                    () = writer_notice(registry) => {},
                    () = target.appended(found.start_length) => {},
                }
            })))
        }
        .boxed()
    }

    fn terminal_wait_turn(
        &self,
        reference: SessionId,
        position: sidekicks_provider::driver::import::terminal::TurnPosition,
    ) -> BoxFuture<'_, Result<Option<TerminalTurn>, DriverError>> {
        async move {
            let target = self
                .terminal_entry(&reference.to_string(), None)
                .await?
                .ok_or_else(gone)?;
            let folder = target.home.config_folder();
            let turn: Option<String> = if let Some(guest) = &target.guest {
                guest
                    .request(TerminalOperation::WaitTurn {
                        folder: folder.to_owned(),
                        session: target.native.clone(),
                        position,
                    })
                    .await
                    .map_err(internal)?
            } else {
                crate::session::conversation_file::terminal_wait_turn(
                    folder,
                    &target.native,
                    &position,
                )
                .await
                .map_err(internal)?
            };
            Ok(turn.map(|turn| TerminalTurn {
                reference,
                provider: crate::DESCRIPTOR.provider_id(),
                conversation: target.native,
                turn,
            }))
        }
        .boxed()
    }

    fn wait_for_terminal_turn(
        &self,
        reference: SessionId,
        turn: TerminalTurn,
    ) -> BoxFuture<'_, Result<Option<SessionWaitEnd>, DriverError>> {
        async move {
            if !turn.belongs_to(reference, &crate::DESCRIPTOR.provider_id()) {
                return Err(gone());
            }
            let mut idle = IdleNotice::Unrequested;
            loop {
                let mut availability = self.when_terminal_sessions_change();
                let homes = terminal_homes(&self.sources).await?;
                let mut target = self.terminal_owner(
                    &reference.to_string(),
                    turn.conversation.clone(),
                    homes,
                    None,
                )?;
                let mut registry = writer_notice(self.watch_activity(reference, &mut target).await);
                let activity = target.listed.as_ref().map(|entry| &entry.activity);
                // A transcript append does not require another invocation of the CLI.
                loop {
                    let reply = target.turn(&turn.turn).await?;
                    if reply.has_advanced {
                        return Ok(reply.end);
                    }
                    if let Some(StandaloneTerminalActivity::WaitingOnPerson { waiting_for }) =
                        activity
                    {
                        return Ok(Some(SessionWaitEnd::NeedsPerson {
                            what: waiting_for.clone().unwrap_or_default(),
                        }));
                    }
                    let ended = matches!(idle, IdleNotice::Received)
                        || matches!(activity, Some(StandaloneTerminalActivity::Idle));
                    // Only a completed transcript answer or failure survives process exit.
                    if (ended || activity.is_none())
                        && let Some(end) = reply.end
                    {
                        return Ok(Some(end));
                    }
                    let active = !ended && activity.is_some();
                    if active && matches!(idle, IdleNotice::Unrequested) {
                        idle = match self.request_terminal_idle(&target).await {
                            Ok(notice) => IdleNotice::Waiting(notice),
                            Err(error) => {
                                tracing::warn!(%error, "could not subscribe to terminal idle");
                                IdleNotice::Unavailable
                            }
                        };
                    }
                    // While the terminal is working, prefer its own idle edge over
                    // rescanning the full branch on every intermediate append.
                    let watch_file = !active || !matches!(idle, IdleNotice::Waiting(_));
                    tokio::select! {
                        () = &mut registry => break,
                        () = &mut availability => break,
                        received = idle.receive() => {
                            if !received {
                                return Ok(None);
                            }
                            idle = IdleNotice::Received;
                        }
                        () = target.appended(reply.start_length), if watch_file => {}
                    }
                }
            }
        }
        .boxed()
    }
}

struct TerminalEntry {
    home: ClaudeRegistryHome,
    native: String,
    listed: Option<StandaloneTerminalSession>,
    guest: Option<GuestTerminal>,
}

// At most one subscription per wait, including across registry changes.
enum IdleNotice {
    Unrequested,
    Waiting(BoxFuture<'static, bool>),
    Received,
    Unavailable,
}

impl IdleNotice {
    async fn receive(&mut self) -> bool {
        match self {
            Self::Waiting(notice) => notice.await,
            Self::Unrequested | Self::Received | Self::Unavailable => std::future::pending().await,
        }
    }
}

// An unavailable registry must leave the other wake sources armed.
fn writer_notice(registry: std::io::Result<BoxFuture<'static, ()>>) -> BoxFuture<'static, ()> {
    registry.unwrap_or_else(|error| {
        tracing::warn!(kind = ?error.kind(), "could not observe the terminal writer");
        std::future::pending().boxed()
    })
}

impl ClaudeDriver {
    // Arm before listing. An unavailable list cannot hide an exact transcript record.
    async fn watch_activity(
        &self,
        reference: SessionId,
        target: &mut TerminalEntry,
    ) -> std::io::Result<BoxFuture<'static, ()>> {
        let registry = tokio::time::timeout(
            CLAUDE_REQUEST_DEADLINE,
            terminal_change(
                target.home.config_folder(),
                target.guest.as_ref(),
                target.native.clone(),
            ),
        )
        .await
        .map_err(std::io::Error::from)
        .and_then(|change| change);
        let _one_read = self.standalone_list.lock().await;
        target.listed = self
            .listed_terminal(
                &reference.to_string(),
                std::slice::from_ref(&target.home),
                ListPurpose::Activity,
            )
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(%error, "could not verify terminal activity");
                None
            });
        registry
    }

    async fn request_terminal_idle(
        &self,
        target: &TerminalEntry,
    ) -> Result<BoxFuture<'static, bool>, DriverError> {
        let inboxes = &self.parts()?.establishment.task_services.inboxes;
        let daemon_inbox = inboxes
            .receipt_address(target.home.place())
            .await
            .map_err(internal)?;
        let receiver = target.receiver().await?.ok_or_else(gone)?;
        let notice = mint_uuid_v7().to_string();
        let (guard, idle) = inboxes.peer_replies().listen_for_idle(notice.clone());
        request_idle_notice(
            &receiver,
            daemon_inbox.as_str(),
            &notice,
            PermissionLevel::Ask,
        )
        .await
        .map_err(internal)?;
        Ok(Box::pin(async move {
            let _guard = guard;
            idle.await.is_ok()
        }))
    }

    /// Resolve the live terminal again before every page. Never reopen its path from a cursor.
    pub(crate) async fn terminal_history(
        &self,
        request: TerminalRead,
    ) -> Result<Option<TerminalPage>, DriverError> {
        let target = self
            .terminal_entry(&request.reference.to_string(), None)
            .await?
            .ok_or_else(gone)?;
        let folder = target.home.config_folder();
        let Some(guest) = &target.guest else {
            return terminal_page(folder, &target.native, &request).await;
        };
        guest_history(
            guest,
            TerminalOperation::History {
                folder: folder.to_owned(),
                session: target.native,
                request,
            },
        )
        .await
    }

    /// An accepted callback may outlive its process. Only its original configuration
    /// home can supply its input. Fails if the home or conversation cannot be read.
    pub(crate) async fn terminal_callback(
        &self,
        request: TerminalInvocation,
    ) -> Result<Option<TerminalInput>, DriverError> {
        let target = self
            .terminal_entry(&request.reference.to_string(), Some(&request.conversation))
            .await?
            .ok_or_else(gone)?;
        if target
            .listed
            .as_ref()
            .is_some_and(|listed| listed.id != request.conversation || listed.process_id.is_none())
        {
            return Ok(None);
        }
        let folder = target.home.config_folder();
        let input = if let Some(guest) = &target.guest {
            guest_history(
                guest,
                TerminalOperation::Invocation {
                    folder: folder.to_owned(),
                    request,
                },
            )
            .await?
        } else {
            terminal_input(folder, &request).await?
        };
        // A running writer may not yet have flushed the invocation.
        if input.is_none()
            && target
                .listed
                .as_ref()
                .is_some_and(|entry| !matches!(&entry.activity, StandaloneTerminalActivity::Idle))
        {
            return Err(internal(std::io::Error::from(
                std::io::ErrorKind::WouldBlock,
            )));
        }
        Ok(input.map(|mut input| {
            input.name = target.listed.and_then(|listed| listed.name);
            input
        }))
    }

    /// Compare the current registry socket with the process in the supported listing.
    pub(crate) async fn terminal_receiver(
        &self,
        reference: &str,
    ) -> Result<Option<TerminalSession>, DriverError> {
        let Some(target) = self.terminal_entry(reference, None).await? else {
            return Ok(None);
        };
        target.receiver().await
    }

    async fn listed_terminal(
        &self,
        reference: &str,
        homes: &[ClaudeRegistryHome],
        purpose: ListPurpose,
    ) -> Result<Option<StandaloneTerminalSession>, DriverError> {
        let mut entries = read_standalone_sessions(&self.sources, homes, &self.launcher, purpose)
            .await?
            .into_iter()
            .filter(|entry| entry.reference.text().as_str() == reference);
        let listed = entries.next();
        if entries.next().is_some() {
            return Err(gone());
        }
        Ok(listed)
    }

    async fn terminal_entry(
        &self,
        reference: &str,
        recorded: Option<&str>,
    ) -> Result<Option<TerminalEntry>, DriverError> {
        let _one_read = self.standalone_list.lock().await;
        let homes = terminal_homes(&self.sources).await?;
        let listed = self
            .listed_terminal(reference, &homes, ListPurpose::Directory)
            .await?;
        let native = if let Some(conversation) = recorded {
            conversation.to_owned()
        } else if let Some(entry) = &listed {
            entry.id.clone()
        } else {
            return Ok(None);
        };
        self.terminal_owner(reference, native, homes, listed)
            .map(Some)
    }

    fn terminal_owner(
        &self,
        reference: &str,
        native: String,
        homes: Vec<ClaudeRegistryHome>,
        listed: Option<StandaloneTerminalSession>,
    ) -> Result<TerminalEntry, DriverError> {
        let mut owners = homes.into_iter().filter(|home| {
            conversation_reference(
                &crate::DESCRIPTOR.provider_id(),
                home.place(),
                home.config_folder(),
                &native,
            )
            .text()
            .as_str()
                == reference
        });
        let home = owners
            .next()
            .filter(|_| owners.next().is_none())
            .ok_or_else(gone)?;
        let guest = match &home {
            ClaudeRegistryHome::Distribution { guest, .. } => Some(GuestTerminal {
                home: Arc::clone(guest),
                spawner: self.sources.spawner.clone(),
            }),
            ClaudeRegistryHome::Person(_) | ClaudeRegistryHome::Account(_) => None,
        };
        Ok(TerminalEntry {
            home,
            native,
            listed,
            guest,
        })
    }
}

impl TerminalEntry {
    async fn appended(&self, start: u64) {
        if let Err(error) = next_append(
            self.home.config_folder().to_owned(),
            self.native.clone(),
            self.guest.clone(),
            start,
        )
        .await
        {
            tracing::warn!(%error, "could not observe the terminal transcript");
            std::future::pending::<()>().await;
        }
    }

    async fn receiver(&self) -> Result<Option<TerminalSession>, DriverError> {
        let entry = self.listed.as_ref().ok_or_else(gone)?;
        let reference = entry.reference.to_string();
        let folder = self.home.config_folder();
        let receiver = if let Some(guest) = &self.guest {
            let mut session: Option<TerminalSession> = guest
                .request(TerminalOperation::Receiver {
                    place: guest.home.place.clone(),
                    folder: folder.to_owned(),
                    reference,
                })
                .await
                .map_err(internal)?;
            if let Some(receiver) = &mut session {
                receiver.guest = Some(guest.clone());
            }
            session
        } else {
            terminal_session(folder, None, &reference)
                .await
                .map_err(internal)?
        };
        Ok(receiver.filter(|receiver| {
            entry.process_id == Some(receiver.process.id())
                && receiver.session.session_id.as_deref() == Some(self.native.as_str())
        }))
    }

    async fn turn(&self, turn: &str) -> Result<TerminalReply, DriverError> {
        let folder = self.home.config_folder();
        if let Some(guest) = &self.guest {
            return guest
                .request(TerminalOperation::Turn {
                    folder: folder.to_owned(),
                    session: self.native.clone(),
                    turn: turn.to_owned(),
                })
                .await
                .map_err(internal);
        }
        read_terminal_turn(folder, &self.native, turn)
            .await
            .map_err(internal)
    }
}

async fn guest_history<T: serde::de::DeserializeOwned>(
    guest: &GuestTerminal,
    operation: TerminalOperation,
) -> Result<T, DriverError> {
    let mut stream = guest.open(operation).await.map_err(internal)?;
    // A single large tool output can exceed one guest frame. Bound the encoded
    // page by one provider line, allowing JSON escapes and the row metadata.
    let size = tokio::time::timeout(CLAUDE_REQUEST_DEADLINE, stream.read_reply::<usize>())
        .await
        .map_err(internal)?
        .map_err(internal)?;
    if size > 6 * CLAUDE_OUTPUT_LINE_MAX_BYTES + READ_PAGE_MAX_BYTES {
        return Err(internal(std::io::Error::from(
            std::io::ErrorKind::InvalidData,
        )));
    }
    let mut bytes = Vec::new();
    while bytes.len() < size {
        let part = stream.read_bytes_reply().await.map_err(internal)?;
        if part.len() != MAX_FRAME_BYTES.min(size - bytes.len()) {
            return Err(internal(std::io::Error::from(
                std::io::ErrorKind::InvalidData,
            )));
        }
        bytes.extend_from_slice(&part);
    }
    serde_json::from_slice(&bytes).map_err(internal)
}

fn gone() -> DriverError {
    internal(ClaudeInboxDeliveryError::Gone)
}
