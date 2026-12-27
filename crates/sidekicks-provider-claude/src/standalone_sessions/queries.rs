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
use super::{ListPurpose, read_standalone_sessions, registry_environment};
use crate::inbox::deliver::{ClaudeInboxDeliveryError, request_idle_notice};
use crate::inbox::distribution::GuestTerminal;
use crate::inbox::guest::TerminalOperation;
use crate::lifecycle::{ClaudeDriver, internal};
use crate::live_sessions::{ClaudeRegistryHome, TerminalSession, terminal_session};
use crate::session::conversation_file::peer_replies::{distribution::measure, read_terminal_turn};
use crate::session::conversation_file::{
    ClaudeReceipts, find_claude_conversation_file, find_claude_taken_messages, terminal_input,
    terminal_page,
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
            let reply = outcome.reply.map_err(|error| match error {
                ClaudeLaunchError::TurnErrored { text, .. } => {
                    internal(std::io::Error::other(scrub_credentials(&text)))
                }
                error => error.into(),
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
    ) -> BoxFuture<'_, Result<SessionMessageReceipt, DriverError>> {
        async move {
            let Some(target) = self.terminal_entry(&reference.to_string(), None).await? else {
                return Ok(SessionMessageReceipt::Unconfirmed);
            };
            let id = message.to_string();
            let folder = target.home.config_folder();
            let found: ClaudeReceipts = if let Some(guest) = &target.guest {
                guest
                    .request(TerminalOperation::Receipt {
                        folder: folder.to_owned(),
                        session: target.native.clone(),
                        message: id.clone(),
                    })
                    .await
                    .map_err(internal)?
            } else {
                let file = find_claude_conversation_file(folder, &target.native)
                    .await
                    .map_err(internal)?
                    .ok_or_else(gone)?;
                find_claude_taken_messages(&file, std::slice::from_ref(&id))
                    .await
                    .map_err(internal)?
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
            Ok(SessionMessageReceipt::Unconfirmed)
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
        session_id: String,
        turn_record: Option<String>,
    ) -> BoxFuture<'_, Result<Option<SessionWaitEnd>, DriverError>> {
        async move {
            let recorded = turn_record
                .as_deref()
                .map(serde_json::from_str::<TerminalTurn>)
                .transpose()
                .map_err(internal)?;
            if recorded.as_ref().is_some_and(|record| {
                record.provider != crate::DESCRIPTOR.provider_id()
                    || record.reference.text().as_str() != session_id
            }) {
                return Err(gone());
            }
            let conversation = recorded.as_ref().map(|record| record.conversation.as_str());
            let target = self
                .terminal_entry(&session_id, conversation)
                .await?
                .ok_or_else(gone)?;
            let turn_record = recorded.as_ref().map(|record| record.turn.as_str());
            let (end, advanced) = target.turn(turn_record).await?;
            if advanced {
                return Ok(Some(end));
            }
            match target.listed.as_ref().map(|entry| &entry.activity) {
                Some(StandaloneTerminalActivity::WaitingOnPerson { waiting_for }) => {
                    return Ok(Some(SessionWaitEnd::NeedsPerson {
                        what: waiting_for.clone().unwrap_or_default(),
                    }));
                }
                Some(StandaloneTerminalActivity::Idle) | None => return Ok(Some(end)),
                Some(
                    StandaloneTerminalActivity::Working
                    | StandaloneTerminalActivity::Reported { .. },
                ) => {}
            }
            let inboxes = &self.parts()?.establishment.task_services.inboxes;
            let daemon_inbox = inboxes
                .receipt_address(target.home.place())
                .await
                .map_err(internal)?;
            let receiver = target.receiver().await?.ok_or_else(gone)?;
            let notice = mint_uuid_v7().to_string();
            let (_guard, idle) = inboxes.peer_replies().listen_for_idle(notice.clone());
            request_idle_notice(
                &receiver,
                daemon_inbox.as_str(),
                &notice,
                PermissionLevel::Ask,
            )
            .await
            .map_err(internal)?;
            if idle.await.is_err() {
                return Ok(None);
            }
            let (end, _) = target.turn(turn_record).await?;
            Ok(Some(end))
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

impl ClaudeDriver {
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
        Ok(input.map(|arguments| TerminalInput {
            name: target.listed.and_then(|listed| listed.name),
            arguments,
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

    async fn terminal_entry(
        &self,
        reference: &str,
        recorded: Option<&str>,
    ) -> Result<Option<TerminalEntry>, DriverError> {
        let _one_read = self.standalone_list.lock().await;
        let homes = terminal_homes(&self.sources).await?;
        let mut entries = read_standalone_sessions(
            &self.sources,
            &homes,
            &self.launcher,
            ListPurpose::Directory,
        )
        .await?
        .into_iter()
        .filter(|entry| entry.reference.text().as_str() == reference);
        let listed = entries.next();
        if entries.next().is_some() {
            return Err(gone());
        }
        let native = if let Some(conversation) = recorded {
            conversation.to_owned()
        } else if let Some(entry) = &listed {
            entry.id.clone()
        } else {
            return Ok(None);
        };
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
            _ => None,
        };
        Ok(Some(TerminalEntry {
            home,
            native,
            listed,
            guest,
        }))
    }
}

impl TerminalEntry {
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

    async fn turn(&self, turn: Option<&str>) -> Result<(SessionWaitEnd, bool), DriverError> {
        let folder = self.home.config_folder();
        if let Some(guest) = &self.guest {
            return guest
                .request(TerminalOperation::Turn {
                    folder: folder.to_owned(),
                    session: self.native.clone(),
                    turn: turn.map(str::to_owned),
                })
                .await
                .map_err(internal);
        }
        let file = find_claude_conversation_file(folder, &self.native)
            .await
            .map_err(internal)?
            .ok_or_else(gone)?;
        read_terminal_turn(&file, turn).await.map_err(internal)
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
