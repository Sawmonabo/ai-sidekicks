//! Check a single Claude conversation at admission and again on the process that
//! will write. The native registry supplies the process, never an activity guess.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::ownership::ConversationWriter;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::session_messages::{
    WriterRead, conversation_reference, require_desktop_writer,
};
use sidekicks_provider::runtime_binding::store::RuntimeBinding;
use sidekicks_provider::wsl::{GuestHome, GuestTarget, account_guest, session_distribution};

use crate::DESCRIPTOR;
use crate::inbox::distribution::GuestTerminal;
use crate::inbox::guest::TerminalOperation;
use crate::lifecycle::internal;
use crate::live_sessions::conversation_writer;
use crate::session::conversation_home::read_claude_conversation_home;
use crate::session::establishment::spawn_sources::ClaudeSpawnSources;
use crate::session::slots::ClaudeSessionSlots;
use crate::session::state::LiveClaudeSession;
use crate::session::transport::spawn_legs::ClaudeSpawnBoundLegs;
use crate::session::transport::user_message::ClaudeUserFrame;
use crate::spawn::own_setup::ClaudeConfigAccount;

impl ClaudeSpawnSources {
    /// Resolve the original home, including a retained home after a sign-in change.
    pub(crate) async fn saved_writer<'slots>(
        &self,
        slots: impl FnOnce() -> Option<&'slots ClaudeSessionSlots>,
        session_id: SessionId,
        binding: &RuntimeBinding,
        read: WriterRead,
    ) -> Result<ConversationWriter, DriverError> {
        let Some(native) = &binding.resume_handle else {
            return Ok(ConversationWriter::Available);
        };
        let (home, guest, _) = self.saved_home(session_id, binding, read).await?;
        // Resolving a home can wait on the guest. Look up current slots only now.
        let slots = slots();
        let app = slots.and_then(|slots| slots.live_session(session_id));
        if let Some(live) = &app {
            let legs = &live.spawn_bound_legs;
            if live.provider_session_id != *native
                || legs.config_folder().as_ref() != Some(&home)
                || legs.guest.as_ref().map(|guest| &guest.place)
                    != guest.as_ref().map(|guest| &guest.place)
            {
                return Ok(ConversationWriter::Unverified);
            }
        }
        let writer = self
            .writer(home, native, guest, app.as_deref(), read)
            .await
            .map_err(internal)?;
        // A concurrent read can be the only evidence of overlap before stdin
        // wakes. Never apply an earlier process's evidence to its replacement.
        if let Some(live) = app
            && (writer != ConversationWriter::External
                || slots
                    .and_then(|slots| slots.live_session(session_id))
                    .is_some_and(|current| Arc::ptr_eq(&current, &live)))
        {
            return Ok(live.observe_writer(writer));
        }
        Ok(writer)
    }

    /// Resolve the original execution place and configuration for observation and return.
    pub(crate) async fn saved_home(
        &self,
        session_id: SessionId,
        binding: &RuntimeBinding,
        read: WriterRead,
    ) -> Result<(PathBuf, Option<Arc<GuestHome>>, ClaudeConfigAccount), DriverError> {
        let place = session_distribution(&self.spawner, &self.pool, session_id).await?;
        let guest = match &place {
            None => None,
            Some(place) => Some(
                account_guest(
                    &self.spawner,
                    &self.command_search,
                    &DESCRIPTOR,
                    match read {
                        WriterRead::Launch => GuestTarget::Current(place),
                        WriterRead::Current | WriterRead::AfterExit => GuestTarget::Running(place),
                    },
                    None,
                )
                .await?,
            ),
        };
        let home = match read_claude_conversation_home(&binding.runtime_metadata)
            .map_err(internal)?
        {
            Some(home) => home,
            None => self.bound_home(&binding.spawn_config.provider_account_id, guest.as_deref())?,
        };
        let owner = self
            .check_conversation_home(&home, guest.as_deref())
            .await?;
        Ok((home, guest, owner))
    }

    /// A live input or process launch already has an exact configuration and execution place.
    pub(crate) async fn check_writer(
        &self,
        legs: &ClaudeSpawnBoundLegs,
        native: &str,
        app: Option<&LiveClaudeSession>,
    ) -> Result<(), DomainError> {
        let writer = match legs.config_folder() {
            Some(folder) => {
                let result = self
                    .writer(folder, native, legs.guest.clone(), app, WriterRead::Current)
                    .await;
                result.unwrap_or_else(|error| {
                    tracing::warn!(
                        session_id = %legs.session_id,
                        error = &error as &(dyn std::error::Error + 'static),
                        "could not verify the conversation writer"
                    );
                    ConversationWriter::Unverified
                })
            }
            None => ConversationWriter::Unverified,
        };
        let writer = app.map_or(writer, |live| live.observe_writer(writer));
        require_desktop_writer(legs.session_id, writer)
    }

    /// Check the terminal and registry in the selected home. Propagate registry read failures.
    pub(crate) async fn writer(
        &self,
        folder: PathBuf,
        native: &str,
        guest: Option<Arc<GuestHome>>,
        app: Option<&LiveClaudeSession>,
        read: WriterRead,
    ) -> std::io::Result<ConversationWriter> {
        if native.trim().is_empty() {
            return Ok(ConversationWriter::Unverified);
        }
        // The interactive client can wait for consent before its registry
        // entry appears. Its exit still requires a fresh native writer read.
        let reference = conversation_reference(
            &DESCRIPTOR.provider_id(),
            guest.as_ref().map(|home| &home.place),
            &folder,
            native,
        );
        while let Some(exit) = self.processes.terminal_exit(reference) {
            if read != WriterRead::AfterExit {
                return Ok(ConversationWriter::External);
            }
            exit.await;
        }
        let owner = match guest {
            Some(home) => {
                let guest = GuestTerminal {
                    home,
                    spawner: self.spawner.clone(),
                };
                let operation = TerminalOperation::Writer {
                    folder,
                    session: native.to_owned(),
                    child: app.and_then(|live| live.channel.guest_key()),
                    read,
                };
                match read {
                    WriterRead::AfterExit => guest.open(operation).await?.read_reply().await,
                    WriterRead::Current | WriterRead::Launch => guest.request(operation).await,
                }
            }
            None => {
                conversation_writer(
                    &folder,
                    native,
                    app.and_then(|live| live.channel.pinned_process()),
                    read,
                )
                .await
            }
        }?;
        // An opening on this conversation may have won during the native read.
        if owner == ConversationWriter::Available
            && self.processes.terminal_exit(reference).is_some()
        {
            return Ok(ConversationWriter::External);
        }
        Ok(owner)
    }
}

impl LiveClaudeSession {
    // This process can still hold history from before the terminal's last turn.
    fn observe_writer(&self, writer: ConversationWriter) -> ConversationWriter {
        if writer == ConversationWriter::External {
            self.overlapped_terminal.store(true, Ordering::Release);
        }
        if writer == ConversationWriter::Available
            && self.overlapped_terminal.load(Ordering::Acquire)
        {
            ConversationWriter::Reconciling
        } else {
            writer
        }
    }

    /// The observer marks this process even if the terminal exits while the input
    /// is queued. Once stdin accepts a prefix the frame cannot be recalled.
    pub(crate) fn guard_writer(self: &Arc<Self>, frame: &mut ClaudeUserFrame) {
        let process = Arc::downgrade(self);
        frame.require_current(move |accepted| {
            if accepted > 0 {
                return Ok(());
            }
            let live = process.upgrade().ok_or(std::io::ErrorKind::BrokenPipe)?;
            require_desktop_writer(
                live.session_id,
                live.observe_writer(ConversationWriter::Available),
            )
            .map_err(DriverError::from)
            .map_err(std::io::Error::other)
        });
    }
}
