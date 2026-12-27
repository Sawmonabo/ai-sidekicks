//! The `agent.command.*` methods served here: the running-commands subscription, over the
//! session's running set once the session is found, and the person's stop, background and write,
//! each over the set through the driver that started the command; a helper's move to the background
//! goes to that driver once the session's agent tree names the helper live. The daemon
//! releases its own bridge waits directly.

use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_contracts::agent::tree::ChildHandle;
use sidekicks_contracts::command::{
    AgentCommandBackground, AgentCommandBackgroundResponse, AgentCommandBackgroundTarget,
    AgentCommandLocate, AgentCommandLocation, AgentCommandRequest, AgentCommandStop,
    AgentCommandStopResponse, AgentCommandSubscribe, AgentCommandSubscribeFrame,
    AgentCommandSubscribeRequest, AgentCommandWrite,
};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::jsonrpc::streaming::{SubscribeAcknowledgmentResponse, SubscriptionId};
use sidekicks_contracts::method::Method;
use sidekicks_contracts::method_descriptor::NullPayload;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::subagent::SubagentId;
use sidekicks_contracts::session::event_cursor::encode_event_cursor;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::{False, True};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::not_found::session::session_not_found;
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_ipc::stream::feed::Feed;
use sidekicks_provider::command::helper_background::{
    HelperBackgroundParams, helper_not_in_foreground, move_helper_to_background,
};
use sidekicks_provider::command::running_set::{CommandInput, RunningCommandSets};
use sidekicks_provider::driver::capabilities::DriverCapabilityFlag;
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_provider::port::running_command_publisher::CommandStopCause;
use sidekicks_session::agent_tree::controls::ChildRunControlError;
use sidekicks_session::agent_tree::read::{AgentTreeReadError, ResolvedChild, resolve_child};
use sidekicks_session::directory::lookups::session_exists;
use sidekicks_session::transcript::turn_attribution::{RunTurnReads, TurnAttributionError};
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::events::session::read::DamagedFromSequenceReader;

/// What the command methods read and act through.
pub(crate) struct CommandMethodSources {
    /// The read pool the session's existence and a helper's node are read on.
    pub(crate) pool: Arc<DatabaseReadPool>,
    /// The sessions' running commands.
    pub(crate) running: Arc<RunningCommandSets>,
    /// The drivers a session's acts go through.
    pub(crate) providers: Arc<ProviderRegistry>,
    /// Where each session's log is damaged from, so its binding is read from the part before.
    pub(crate) read_damaged_from_sequence: Arc<DamagedFromSequenceReader>,
}

/// Why a command method's read of its session failed.
#[derive(Debug, thiserror::Error)]
enum SessionReadError {
    /// SQLite refused the session's read.
    #[error("the session of a command method could not be read")]
    Read(#[from] rusqlite::Error),
    /// The read pool did not run the read.
    #[error(transparent)]
    Pool(#[from] DatabaseReadError),
    /// The session or its provider was refused.
    #[error(transparent)]
    Refused(#[from] DomainError),
    /// A helper's node or its own run could not be read.
    #[error(transparent)]
    Tree(#[from] AgentTreeReadError),
    /// The command's tool call could not be read.
    #[error(transparent)]
    ToolCall(#[from] TurnAttributionError),
}

/// Registers the running command reads and controls over `sources`; a
/// session this daemon holds no row for, is refused with
/// `session.notFound`, and a helper the session's agent tree does not name under the run given
/// with `agent.childRun.notFound`. Fails the start when one is already registered.
pub(crate) fn register_command_methods(
    registry: &mut MethodRegistryBuilder,
    sources: &Arc<CommandMethodSources>,
) -> Result<(), RegistrationError> {
    let subscribe_sources = Arc::clone(sources);
    registry.register_subscription::<AgentCommandSubscribe, _>(
        move |request: AgentCommandSubscribeRequest,
              _context: HandlerContext,
              subscription_id: SubscriptionId| {
            let sources = Arc::clone(&subscribe_sources);
            async move {
                require_session(&sources.pool, request.session_id).await?;
                let feed: Box<dyn Feed<Emission = AgentCommandSubscribeFrame>> =
                    Box::new(sources.running.subscribe(request.session_id));
                Ok((SubscribeAcknowledgmentResponse { subscription_id }, feed))
            }
            .boxed()
        },
    )?;
    let locate_sources = Arc::clone(sources);
    registry.register::<AgentCommandLocate, _>(move |request, _context: HandlerContext| {
        let sources = Arc::clone(&locate_sources);
        async move { sources.locate(request).await }.boxed()
    })?;
    let stop_sources = Arc::clone(sources);
    registry.register::<AgentCommandStop, _>(move |request, _context: HandlerContext| {
        let sources = Arc::clone(&stop_sources);
        async move {
            if let Some(start) = sources.running.selected_command(&request) {
                sources
                    .running
                    .stop(&sources.providers, &start, CommandStopCause::Person)
                    .await?;
            } else {
                require_session(&sources.pool, request.session_id).await?;
            }
            Ok(AgentCommandStopResponse {
                command_id: request.command_id,
                stopped: True::default(),
            })
        }
        .boxed()
    })?;
    let background_sources = Arc::clone(sources);
    registry.register::<AgentCommandBackground, _>(move |request, _context: HandlerContext| {
        let sources = Arc::clone(&background_sources);
        async move {
            match &request.target {
                AgentCommandBackgroundTarget::Command {
                    command_id,
                    output_id,
                } => {
                    if let Err(error) = sources
                        .running
                        .move_to_background(
                            &sources.providers,
                            AgentCommandRequest {
                                session_id: request.session_id,
                                command_id: command_id.clone(),
                                output_id: *output_id,
                            },
                        )
                        .await
                    {
                        require_session(&sources.pool, request.session_id).await?;
                        return Err(error);
                    }
                }
                AgentCommandBackgroundTarget::Helper {
                    run_id,
                    child_handle,
                } => {
                    let (provider, subagent_id) = sources
                        .live_helper(request.session_id, *run_id, child_handle)
                        .await?;
                    sources
                        .providers
                        .check_capability(&provider, DriverCapabilityFlag::HelperBackground)?;
                    let driver = sources.providers.lookup(&provider)?;
                    let params = HelperBackgroundParams {
                        session_id: request.session_id,
                        run_id: *run_id,
                        child_handle: child_handle.clone(),
                        subagent_id,
                    };
                    move_helper_to_background(driver.as_ref(), params).await?;
                }
                AgentCommandBackgroundTarget::Bridge { wait } => {
                    if !sources
                        .running
                        .release_bridge_wait(request.session_id, *wait)
                        .await
                    {
                        require_session(&sources.pool, request.session_id).await?;
                        return Err(DomainError::new(
                            "The agent is no longer waiting on this call.",
                            RefusalCode::AgentCommandNotInForeground,
                        )
                        .into());
                    }
                }
            }
            Ok(AgentCommandBackgroundResponse {
                target: request.target,
                waiting_in_foreground: False::default(),
            })
        }
        .boxed()
    })?;
    let write_sources = Arc::clone(sources);
    registry.register::<AgentCommandWrite, _>(move |request, context: HandlerContext| {
        let sources = Arc::clone(&write_sources);
        async move {
            let input = CommandInput {
                device_id: context.calling_device(AgentCommandWrite::DESCRIPTOR.method)?,
                transport_id: context.transport_id,
                prompt_id: request.prompt_id,
                text: request.text.map(|text| text.as_str().to_owned()),
                is_end_of_input: request.end_of_input == Some(true),
            };
            if let Err(error) = sources
                .running
                .write(
                    &sources.providers,
                    AgentCommandRequest {
                        session_id: request.session_id,
                        command_id: request.command_id,
                        output_id: request.output_id,
                    },
                    input,
                )
                .await
            {
                require_session(&sources.pool, request.session_id).await?;
                return Err(error);
            }
            Ok(NullPayload)
        }
        .boxed()
    })
}

impl From<SessionReadError> for HandlerError {
    fn from(error: SessionReadError) -> Self {
        match error {
            SessionReadError::Refused(refusal) => Self::Refused(refusal),
            failure @ (SessionReadError::Read(_)
            | SessionReadError::Pool(_)
            | SessionReadError::ToolCall(_)
            | SessionReadError::Tree(_)) => Self::Internal(Box::new(failure)),
        }
    }
}

impl CommandMethodSources {
    // Resolve the run and tool call on the session's own live set. The client need not retain
    // old transcript pages just because a command they opened is still running.
    async fn locate(
        &self,
        request: AgentCommandRequest,
    ) -> Result<AgentCommandLocation, HandlerError> {
        let session_id = request.session_id;
        let opening = self
            .running
            .selected_command(&request)
            .and_then(|row| Some((row.run_id, row.tool_call_id?, row.opening_sequence?)));
        let damaged = Arc::clone(&self.read_damaged_from_sequence);
        let sequence = self
            .pool
            .read(
                ReadLength::Short,
                move |reader| -> Result<_, SessionReadError> {
                    if !session_exists(reader, &session_id)? {
                        return Err(SessionReadError::Refused(session_not_found(&session_id)));
                    }
                    let Some((run_id, call_id, position)) = opening else {
                        return Ok(None);
                    };
                    Ok(
                        RunTurnReads::new(reader, &*damaged).read_tool_call_opening_sequence(
                            &session_id,
                            &run_id,
                            call_id.as_str(),
                            i64::MAX,
                            i64::from(position),
                        )?,
                    )
                },
            )
            .await?
            .filter(|sequence| {
                self.running
                    .selected_command(&request)
                    .is_some_and(|current| {
                        current
                            .opening_sequence
                            .is_some_and(|opening| i64::from(opening) == *sequence)
                    })
            })
            .ok_or_else(|| {
                DomainError::new(
                    "This command has no opening in the session's transcript.",
                    RefusalCode::TranscriptRowNotFound,
                )
            })?;
        Ok(AgentCommandLocation {
            cursor: encode_event_cursor(sequence).expect("a stored event position"),
            after_cursor: encode_event_cursor(sequence - 1).expect("a position before an event"),
        })
    }

    // The provider's own id for the helper `child_handle` of `run_id` in `session_id`; refused
    // `agent.childRun.notFound` for a handle that names no helper of that run, and
    // `agent.command.notInForeground` for one that has finished.
    async fn live_helper(
        &self,
        session_id: SessionId,
        run_id: RunId,
        child_handle: &ChildHandle,
    ) -> Result<(ProviderId, SubagentId), HandlerError> {
        let read_handle = child_handle.clone();
        let child = self
            .pool
            .read(
                ReadLength::Short,
                move |reader| -> Result<Option<ResolvedChild>, SessionReadError> {
                    Ok(resolve_child(reader, &session_id, &read_handle)?)
                },
            )
            .await?
            .filter(|child| child.parent_run_id == run_id)
            .ok_or_else(|| ChildRunControlError::ChildNotFound {
                child_handle: child_handle.clone(),
            })?;
        if child.state.is_terminal() {
            return Err(helper_not_in_foreground(run_id, child_handle).into());
        }
        Ok((child.node.provider_name, child.node.subagent_id))
    }
}

/// Refuses a session this daemon holds no row for. Fails when the read is refused.
pub(in crate::ipc::handlers) async fn require_session(
    pool: &DatabaseReadPool,
    session_id: SessionId,
) -> Result<(), HandlerError> {
    let exists = pool
        .read(
            ReadLength::Short,
            move |reader| -> Result<bool, SessionReadError> {
                Ok(session_exists(reader, &session_id)?)
            },
        )
        .await?;
    if exists {
        Ok(())
    } else {
        Err(session_not_found(&session_id).into())
    }
}
