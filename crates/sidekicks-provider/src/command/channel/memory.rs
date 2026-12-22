//! A command reads its limit once. The system watch outlives its wrapper if a descendant
//! keeps running, and reports only a confirmed memory stop.

use std::sync::Arc;

use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::session::controls::events::{SessionNotice, SessionNoticePostedPayload};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_platforms::ToolMemoryCap;
use sidekicks_store::events::session::appender::{
    SessionEventAppender, SessionEventDraft, SessionEventEmitError, SessionEventLinkage,
};

use super::endpoint::CommandEndpoint;
use super::{DaemonRequest, PartyId};

/// The daemon's mutable setting and the session log that receives memory stops.
pub(in crate::command) struct ToolMemoryLimits {
    /// Records confirmed stops and unavailable limits.
    pub(in crate::command) appender: Arc<SessionEventAppender>,
    /// The current byte limit, if one was set.
    pub(in crate::command) read: Box<dyn Fn() -> Option<SafeInt<1>> + Send + Sync>,
}

/// The command and its requested limit at admission.
pub(super) struct CommandMemoryLimit {
    appender: Arc<SessionEventAppender>,
    session_id: SessionId,
    command: NonEmptyText,
    cap_bytes: SafeInt<1>,
}

impl ToolMemoryLimits {
    /// Takes the setting at this command's start. An empty setting needs no system calls.
    pub(super) fn for_command(
        &self,
        session_id: SessionId,
        command: &str,
    ) -> Option<CommandMemoryLimit> {
        let cap_bytes = (self.read)()?;
        let command = NonEmptyText::new(command.to_owned())
            .unwrap_or_else(|| NonEmptyText::new("Empty command".to_owned()).expect("a label"));
        Some(CommandMemoryLimit {
            appender: Arc::clone(&self.appender),
            session_id,
            command,
            cap_bytes,
        })
    }
}

impl CommandMemoryLimit {
    /// Installs this tree's cap before the wrapper gets its launch instruction.
    pub(super) async fn prepare(self, channel: &CommandEndpoint, party: PartyId) -> DaemonRequest {
        let memory_group = match channel.limit_memory(party, self.cap_bytes.get()).await {
            Ok(ToolMemoryCap { group, stopped }) => {
                tokio::spawn(async move {
                    match stopped.await {
                        Ok(false) => {}
                        Ok(true) => self.report(true).await,
                        Err(error) => {
                            tracing::warn!(%error, "the system lost the tool memory result");
                        }
                    }
                });
                group
            }
            Err(error) => {
                tracing::warn!(%error, "the system could not apply the tool memory cap");
                self.report(false).await;
                None
            }
        };
        DaemonRequest::Go { memory_group }
    }

    async fn report(self, was_stopped: bool) {
        let Self {
            session_id,
            command,
            cap_bytes,
            appender,
        } = self;
        let notice = if was_stopped {
            SessionNotice::ToolMemoryCapReached {
                session_id,
                command,
                cap_bytes,
            }
        } else {
            SessionNotice::ToolMemoryCapUnavailable {
                session_id,
                command,
                cap_bytes,
            }
        };
        let result = async {
            let draft = SessionEventDraft::of_session(
                session_id,
                &SessionEvent::SessionNoticePosted(SessionNoticePostedPayload::Notice(notice)),
            )?;
            appender
                .append(draft, SessionEventLinkage::default())
                .await?;
            Ok::<_, SessionEventEmitError>(())
        }
        .await;
        if let Err(error) = result {
            tracing::warn!(%error, "the session could not record a tool memory notice");
        }
    }
}
