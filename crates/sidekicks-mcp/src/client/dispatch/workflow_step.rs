//! The workflow step's tool call: a step calls a tool server's tool over its session's standing
//! connection through the daemon's one dispatch, and its end is written inline.

use std::error::Error;
use std::ops::ControlFlow::{self, Break, Continue};
use std::pin::{Pin, pin};
use std::sync::Arc;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_ipc::redaction::RedactedError;
use sidekicks_platforms::{PathRules, Spawner};
use sidekicks_provider::driver::child_records::DaemonChildRecords;
use sidekicks_provider::driver::command_sandbox::stdio::{StdioHelper, StdioSandbox};
use sidekicks_provider::driver::mcp_server::resources::{
    McpProgramSandbox, McpServerLaunch, McpServerReach, McpToolTimeout,
};
use sidekicks_provider::port::agent_hook::HookDispatch;
use sidekicks_provider::port::tool_server_route::FrontedConnection;
use sidekicks_provider::run::posture::{CURATED_CREDENTIAL_POLICY_REF, ExecutionPostureService};
use sidekicks_provider::spawn_environment::{
    ProviderEnvironmentRequest, ReservedEnvironmentNames, SessionEnvironment,
    build_conversation_command_environment,
};
use sidekicks_provider::wsl::GuestHome;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_workflow::engine::ports::PortError;
use sidekicks_workflow::engine::ports::attached::AttachedCall;
use sidekicks_workflow::engine::ports::tool_call::{
    StepToolCall, StepToolCallEnd, StepToolCaller, StepToolPreparation, StepToolTarget,
    ToolCommandId,
};
use sidekicks_workflow::runs::step_action::StepAction;
use sidekicks_workspace::machine_settings::MachineSettingsReader;
use tokio::sync::watch;

use crate::binding::store::McpBindingKey;
use crate::client::connection::McpServerConnection;
use crate::client::connection::standing::McpStandingConnection;
use crate::client::dispatch::{
    DispatchTool, McpCallCompletionError, McpDispatchedCall, McpToolDispatch, McpToolDispatchError,
};
use crate::client::stdio::McpServerSandbox;
use crate::client::tasks::{McpTaskContact, McpTaskDispatchIdentity, McpToolCall, McpToolCallEnd};
use crate::client::{ConnectionOwner, McpClient, StandingKey};
use crate::command_receipts::{CommandOutcome, CommandReceiptError, read_step_receipt};
use crate::inventory_service::McpInventoryService;
use crate::inventory_service::tool::{WorkflowGrant, WorkflowServer, WorkflowToolApproval};
use crate::sign_in::service::SignInService;

/// Calls the tools workflow steps call: each over its session's standing connection to the
/// server, through the daemon's one dispatch, its end written before it returns.
#[derive(Clone)]
pub struct McpStepToolCaller {
    client: Arc<McpClient>,
    dispatch: Arc<McpToolDispatch>,
}

impl McpStepToolCaller {
    /// A caller reaching the servers through `client` and recording each call through `dispatch`.
    pub fn new(client: Arc<McpClient>, dispatch: Arc<McpToolDispatch>) -> Self {
        Self { client, dispatch }
    }

    /// Dispatches a saved hook on the conversation's captured grant. Fails if its exact
    /// route no longer admits this call. Cancellation before the claim writes no receipt.
    pub async fn call_tool(
        &self,
        call: StepToolCall,
        grant: &Arc<dyn FrontedConnection>,
        hook: HookDispatch,
    ) -> Result<StepToolCallEnd, PortError> {
        hook.check()?;
        let (standing, connection) = tokio::select! {
            biased;
            () = call.cancel.cancelled() => return Ok(StepToolCallEnd::Canceled),
            () = self.client.stopping.cancelled() => return Ok(StepToolCallEnd::Stopping),
            result = self.client.hook_connection(
                call.session_id, &call.server, call.tool.as_str(), grant, &hook,
            ) => result.map_err(|failure| failure.message.into_owned())?,
        };
        self.dispatch_call(&standing, Some(connection), call, Some(hook))
            .await
    }

    async fn dispatch_call(
        &self,
        standing: &McpStandingConnection,
        connection: Option<Arc<McpServerConnection>>,
        mut call: StepToolCall,
        hook: Option<HookDispatch>,
    ) -> Result<StepToolCallEnd, PortError> {
        let contact = watch::Sender::new(McpTaskContact::Reached);
        let answer = self
            .dispatch
            .call(
                standing,
                connection,
                take_call(&mut call, hook, None),
                &contact,
                &call.cancel,
            )
            .await;
        finish(answer, &call, None).await
    }

    /// Adds the services for checking a workflow's binding and starting its server.
    pub fn for_workflows(&self, services: WorkflowToolServices) -> Arc<dyn StepToolCaller> {
        Arc::new(WorkflowTools {
            caller: self.clone(),
            services,
            openings: KeyedLock::new(),
        })
    }
}

fn take_call(
    call: &mut StepToolCall,
    hook: Option<HookDispatch>,
    workflow_timeout: Option<McpToolTimeout>,
) -> McpToolCall {
    McpToolCall {
        workflow_timeout,
        hook,
        claimed: None,
        dispatch: McpTaskDispatchIdentity {
            command_id: call.command_id.to_string(),
            tool_name: call.tool.as_str().to_owned(),
        },
        arguments: call.arguments.take(),
        run_id: call.run_id,
    }
}

async fn finish(
    answer: Result<McpDispatchedCall, McpToolDispatchError>,
    call: &StepToolCall,
    target: Option<StepToolTarget<'_>>,
) -> Result<StepToolCallEnd, PortError> {
    let mut dispatched = match answer {
        Ok(dispatched) => dispatched,
        Err(
            McpToolDispatchError::Canceled
            | McpToolDispatchError::Receipt(CommandReceiptError::Canceled),
        ) => return Ok(StepToolCallEnd::Canceled),
        Err(McpToolDispatchError::ClientStopping) => return Ok(StepToolCallEnd::Stopping),
        Err(error) => return Err(error.into()),
    };
    // The transport can return Canceled for an unconfirmed stop, or an error
    // after sending. Use the receipt's certainty for both recovery and this wait.
    let unknown =
        (dispatched.outcome == CommandOutcome::Unknown).then_some(StepToolCallEnd::Unknown);
    if !matches!(call.command_id, ToolCommandId::Independent(_))
        && let Some(target) = target
        && let Some(end) = unknown
            .clone()
            .or_else(|| dispatched.end.as_ref().ok().cloned().map(Into::into))
    {
        // Once the server has canceled the task, a sibling park cannot claim its
        // cancellation while the receipt is being stored. Still await that write.
        if matches!(end, StepToolCallEnd::Canceled)
            && dispatched.outcome == CommandOutcome::Failed
            && dispatched.settled_write.is_none()
        {
            target.confirm_canceled(call);
        }
        dispatched.step_answer = call.command_id.answer(end, target.redaction);
    }
    let (end, written) = dispatched.complete().await;
    match written {
        Ok(()) | Err(McpCallCompletionError::Settled) => {}
        Err(McpCallCompletionError::ClientStopping) => return Ok(StepToolCallEnd::Stopping),
        Err(error) if unknown.is_some() => {
            tracing::error!(
                error = &RedactedError::new(&error) as &(dyn Error + 'static),
                "could not record the tool call's unknown outcome"
            );
        }
        Err(error) => {
            // The driver settles canceled even when the receipt write fails.
            if matches!(call.command_id, ToolCommandId::Item { .. })
                && matches!(end, Ok(McpToolCallEnd::Canceled))
            {
                tracing::error!(
                    error = &RedactedError::new(&error) as &(dyn Error + 'static),
                    "could not record the tool call's cancellation"
                );
            }
            return Err(error.into());
        }
    }
    match unknown {
        Some(end) => Ok(end),
        None => Ok(end?.into()),
    }
}

/// The services for resolving and launching a workflow's selected binding.
pub struct WorkflowToolServices {
    /// The current declarations, settings and provider registry.
    pub inventory: Arc<McpInventoryService>,
    /// Supplies the daemon's authorization for a signed-in server.
    pub sign_ins: Arc<SignInService>,
    /// Starts program servers and resolves distribution homes.
    pub spawner: Spawner,
    /// Base environment for a native program.
    pub environment: sidekicks_platforms::LoginEnvironment,
    /// Environment names the provider owns.
    pub reserved: Arc<ReservedEnvironmentNames>,
    /// Resolves a distribution's own provider command.
    pub settings: Arc<dyn MachineSettingsReader>,
    /// Tracks launched children across daemon restarts.
    pub records: Arc<dyn DaemonChildRecords>,
    /// Resolves the credential policy for a launch.
    pub execution_postures: Arc<ExecutionPostureService>,
}

struct WorkflowTools {
    caller: McpStepToolCaller,
    services: WorkflowToolServices,
    openings: KeyedLock<StandingKey>,
}

struct WorkflowLaunch {
    reach: McpServerReach,
    sandbox: Option<McpServerSandbox>,
    transport_revision: Option<blake3::Hash>,
}

impl WorkflowLaunch {
    fn timeout_for(&self, grant: &WorkflowGrant) -> Option<McpToolTimeout> {
        (self.transport_revision == grant.transport_revision).then(|| self.reach.tool_timeout())
    }
}

// The inventory hides values such as query parameters and environment variables.
// Compare the actual launch without saving those values or tying the peer to a call's clock.
fn transport_revision(
    reach: &McpServerReach,
    sandbox: Option<&McpServerSandbox>,
) -> Result<blake3::Hash, PortError> {
    fn ordered(pairs: &[(String, String)]) -> Vec<(&str, &str)> {
        let mut entries: Vec<_> = pairs
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect();
        entries.sort_by_key(|(name, _)| *name);
        entries
    }

    let mut digest = blake3::Hasher::new();
    match reach {
        McpServerReach::Address {
            address,
            distribution,
            requires_sign_in,
            headers,
            startup_timeout: _,
            tool_timeout: _,
        } => serde_json::to_writer(
            &mut digest,
            &(
                "address",
                distribution,
                address.as_str(),
                requires_sign_in,
                ordered(headers),
            ),
        )?,
        McpServerReach::Stdio {
            program,
            arguments,
            working_folder,
            distribution,
            process_environment,
            server_environment,
            sandbox_profiles,
            startup_timeout: _,
            tool_timeout: _,
        } => {
            let sandbox = sandbox.map(|sandbox| (&sandbox.provider, &sandbox.policy.command));
            serde_json::to_writer(
                &mut digest,
                &(
                    "stdio",
                    distribution,
                    program,
                    arguments,
                    working_folder
                        .as_ref()
                        .map(|path| path.as_os_str().as_encoded_bytes()),
                    ordered(process_environment),
                    ordered(server_environment),
                    sandbox,
                    sandbox_profiles,
                ),
            )?;
        }
    }
    Ok(digest.finalize())
}

fn workflow_key(call: &StepToolCall, target: StepToolTarget<'_>) -> StandingKey {
    let owner = ConnectionOwner::Workflow {
        binding: Box::new(McpBindingKey::of(target.binding)),
        sandboxed: target.permission_level == PermissionLevel::Sandboxed,
        place: target.place.cloned(),
        working_folder: target.working_folder.to_owned(),
    };
    (call.session_id, call.server.as_str().to_owned(), owner)
}

impl WorkflowTools {
    // Serialize startup on one feed. Approval and the call never hold the launch lock.
    async fn open(
        &self,
        key: StandingKey,
        standing: &McpStandingConnection,
        target: StepToolTarget<'_>,
        approval: &mut WorkflowToolApproval,
        new_call: bool,
    ) -> Result<(Arc<McpServerConnection>, McpToolTimeout), PortError> {
        let _hold = self.openings.acquire(key.clone()).await;
        let services = &self.services;
        services
            .inventory
            .check_workflow_selection(target, approval)
            .await?;
        let server = Arc::clone(&approval.server);
        let reusable = if let Some(connection) = standing.current()
            && !connection.service.is_closed()
            && let Some(grant) = &connection.scope.workflow
            && grant.server == server
        {
            // Keep the original peer for an accepted task. A new call needs
            // fresh evidence of any values the inventory omitted.
            if new_call && server.entry_revision.is_none() {
                Some((grant.guest.clone(), connection))
            } else if grant.renew(approval) && connection.has_current_sign_in().await? {
                let timeout = connection.requests.tool_timeout;
                return Ok((connection, timeout));
            } else {
                None
            }
        } else {
            None
        };
        let binding = target.binding;
        let guest = match (
            &reusable,
            sidekicks_workspace::wsl::distribution_place(target.place),
        ) {
            (Some((guest, _)), _) => guest.clone(),
            (None, Some(place)) => {
                let mut home = sidekicks_provider::wsl::prepare_home(
                    &services.spawner,
                    place,
                    services
                        .inventory
                        .sources
                        .providers
                        .descriptor(binding.provider())?,
                    None,
                )
                .await?;
                let settings = services.settings.read_machine_settings().await?;
                home.command = sidekicks_provider::installation::command_override(
                    &settings.provider_command_paths,
                    binding.provider(),
                    target.place,
                )
                .map(|path| path.as_str().to_owned());
                Some(Arc::new(home))
            }
            (None, None) => None,
        };
        let launch = self.read_launch(target, &server, guest.as_ref()).await?;
        services
            .inventory
            .check_workflow_selection(target, approval)
            .await?;
        if let Some((_, connection)) = reusable
            && let Some(grant) = &connection.scope.workflow
            && let Some(timeout) = launch.timeout_for(grant)
            && grant.renew(approval)
            && connection.has_current_sign_in().await?
        {
            // Existing calls retain their clocks when only the deadline changed.
            return Ok((connection, timeout));
        }
        let WorkflowLaunch {
            reach,
            sandbox,
            transport_revision,
        } = launch;
        let timeout = reach.tool_timeout();
        let client = &self.caller.client;
        let mut scope = client.connection_scope(key.0, binding.server_name().clone());
        scope.binding = Some(binding.clone());
        scope.sandbox = sandbox;
        if !server.lifetime.is_current() {
            return Err("The MCP server was removed.".into());
        }
        let grant = Arc::new(WorkflowGrant::new(
            &services.inventory,
            approval,
            guest,
            transport_revision,
        ));
        scope.workflow = Some(Arc::clone(&grant));
        if let Some(caller) = target.caller {
            caller.check()?;
        }
        let connection =
            McpServerConnection::reach(scope, reach, &services.spawner, Some(&services.sign_ins))
                .await?;
        // Initialization can outlast a project, account or tool setting change. Check
        // fresh provider evidence before publishing, then check any wait on the old peer.
        let authorized = services
            .inventory
            .hold_workflow_tool(target, approval, || {
                self.check_transport(target, &grant, timeout)
            })
            .await;
        let timeout = match authorized {
            Ok(Some((_hold, timeout))) if grant.renew(approval) => timeout,
            Ok(hold) => {
                drop(hold);
                connection.close().await;
                return Err("The tool’s settings changed during startup.".into());
            }
            Err(error) => {
                connection.close().await;
                return Err(error);
            }
        };
        let opened = client.publish_connection(key.clone(), connection).await;
        if let Err(error) = services
            .inventory
            .check_workflow_selection(target, approval)
            .await
        {
            client.withdraw(&key, &opened);
            return Err(error);
        }
        if !grant.renew(approval)
            || !standing
                .current()
                .is_some_and(|live| Arc::ptr_eq(&live, &opened))
        {
            return Err("The workflow’s tool connection changed during startup.".into());
        }
        Ok((opened, timeout))
    }

    async fn read_launch(
        &self,
        target: StepToolTarget<'_>,
        server: &WorkflowServer,
        guest: Option<&Arc<GuestHome>>,
    ) -> Result<WorkflowLaunch, PortError> {
        let services = &self.services;
        let binding = target.binding;
        let providers = &services.inventory.sources.providers;
        let driver = providers.lookup(binding.provider())?;
        let descriptor = providers.descriptor(binding.provider())?;
        let policy = services
            .execution_postures
            .resolve_credential_policy(CURATED_CREDENTIAL_POLICY_REF)
            .await?;
        let native;
        let (base, rules) = if let Some(guest) = guest {
            (guest.environment.as_slice(), PathRules::Posix)
        } else {
            native = services.environment.snapshot();
            (native.as_ref(), PathRules::NATIVE)
        };
        let environment = build_conversation_command_environment(&ProviderEnvironmentRequest {
            session: SessionEnvironment {
                base,
                every_project_rows: &[],
                project_rows: target.environment_rows,
                reserved_names: &services.reserved,
                rules,
            },
            descriptor,
            deny_env_vars: policy.deny_env_vars,
            credential_homes: &[],
        })?;
        let reach = driver
            .read_mcp_server_reach(McpServerLaunch {
                sandboxed: target.permission_level == PermissionLevel::Sandboxed,
                binding: binding.clone(),
                provider_account_id: server.account.clone(),
                root_folder: server.root_folder.clone(),
                entry_revision: server.entry_revision,
                guest: guest.cloned(),
                working_folder: target.working_folder.to_owned(),
                environment,
            })
            .await?;
        let sandbox = if target.permission_level == PermissionLevel::Sandboxed
            && matches!(reach, McpServerReach::Stdio { .. })
        {
            Some(McpServerSandbox {
                driver,
                provider: binding.provider().clone(),
                policy: McpProgramSandbox {
                    records: Arc::clone(&services.records),
                    command: StdioSandbox {
                        helper: StdioHelper::Server,
                        working_folder: target.working_folder.to_owned(),
                        guest_command: guest.and_then(|home| home.command.clone()),
                        deny_paths: guest.map_or(policy.deny_paths, |home| home.deny_paths.clone()),
                        profiles: Vec::new(),
                    },
                },
            })
        } else {
            None
        };
        let transport_revision = server
            .entry_revision
            .is_none()
            .then(|| transport_revision(&reach, sandbox.as_ref()))
            .transpose()?;
        Ok(WorkflowLaunch {
            reach,
            sandbox,
            transport_revision,
        })
    }

    async fn check_transport(
        &self,
        target: StepToolTarget<'_>,
        grant: &WorkflowGrant,
        timeout: McpToolTimeout,
    ) -> Result<Option<McpToolTimeout>, PortError> {
        if grant.server.entry_revision.is_some() {
            return Ok(Some(timeout));
        }
        let launch = self
            .read_launch(target, &grant.server, grant.guest.as_ref())
            .await?;
        Ok(launch.timeout_for(grant))
    }

    // Before a claim, a cancellation can drop the entire read, including a partial tool listing.
    async fn before_dispatch<T>(
        &self,
        standing: &McpStandingConnection,
        call: &StepToolCall,
        caller: Option<&AttachedCall>,
        work: Pin<&mut impl Future<Output = Result<T, PortError>>>,
    ) -> Result<ControlFlow<StepToolCallEnd, T>, PortError> {
        tokio::select! {
            biased;
            () = self.caller.client.stopping.cancelled() => Ok(Break(StepToolCallEnd::Stopping)),
            () = standing.closed() => Ok(Break(StepToolCallEnd::Unknown)),
            () = call.cancel.cancelled() => Ok(Break(StepToolCallEnd::Canceled)),
            answer = AttachedCall::prepare(caller, work) => answer?.map(Continue),
        }
    }
}

impl StepToolCaller for WorkflowTools {
    fn prepare<'call>(
        &'call self,
        call: &'call mut StepToolCall,
        target: StepToolTarget<'call>,
    ) -> BoxFuture<'call, Result<StepToolPreparation<'call>, PortError>> {
        async move {
            let key = workflow_key(call, target);
            let standing = self.caller.client.standing_for(key.clone());
            let _tracked = standing.track();
            let inventory = &self.services.inventory;
            let select_tool = async {
                let mut approval = inventory.workflow_tool_approval(target, &call.tool).await?;
                let (connection, timeout) = self
                    .open(key, &standing, target, &mut approval, true)
                    .await?;
                let (metadata, revision) = connection.tool(call.tool.as_str()).await?;
                inventory
                    .check_workflow_selection(target, &mut approval)
                    .await?;
                let tool = DispatchTool {
                    connection,
                    is_task_tool: metadata.is_task_tool,
                    approval_revision: Some(revision),
                };
                Ok((approval, metadata.annotations, tool, timeout))
            };
            let selection = self
                .before_dispatch(&standing, call, target.caller, pin!(select_tool))
                .await?;
            let (mut approval, annotations, tool, timeout) = match selection {
                Break(end) => return Ok(StepToolPreparation::Ended(end)),
                Continue(selected) => selected,
            };
            let action = StepAction::McpCall {
                binding: target.binding.clone(),
                tool: call.tool.clone(),
                approval_mode: approval.mode,
                annotations,
                lifetime: approval.server.lifetime.clone(),
            };
            let dispatch = async move {
                let _tracked = standing.track();
                let Some(grant) = tool.connection.scope.workflow.as_ref() else {
                    return Ok(None);
                };
                let check = inventory.hold_workflow_tool(target, &mut approval, || {
                    self.check_transport(target, grant, timeout)
                });
                let verification = self
                    .before_dispatch(&standing, call, target.caller, pin!(check))
                    .await?;
                let (hold, timeout) = match verification {
                    Break(end) => return Ok(Some(end)),
                    // An unrelated edit can advance the revision while approval waits.
                    Continue(Some(checked))
                        if tool.is_current(&standing) && grant.renew(&approval) =>
                    {
                        checked
                    }
                    // Ask the step to prepare again before admission or any receipt.
                    Continue(_) => return Ok(None),
                };
                if let Some(caller) = target.caller {
                    caller.admit()?;
                }
                let contact = watch::Sender::new(McpTaskContact::Reached);
                let answer = self
                    .caller
                    .dispatch
                    .call_on(
                        &standing,
                        tool,
                        take_call(call, None, Some(timeout)),
                        &contact,
                        &call.cancel,
                        Some(hold),
                    )
                    .await;
                finish(answer, call, Some(target)).await.map(Some)
            }
            .boxed();
            Ok(StepToolPreparation::Ready { action, dispatch })
        }
        .boxed()
    }

    fn reattach<'call>(
        &'call self,
        call: &'call StepToolCall,
        target: StepToolTarget<'call>,
    ) -> BoxFuture<'call, Result<Option<StepToolCallEnd>, PortError>> {
        async move {
            let command = call.command_id.clone();
            let inventory = &self.services.inventory;
            let recovered = inventory
                .sources
                .reads
                .read(ReadLength::Short, move |connection| {
                    let answer = command.read_answer(connection)?;
                    let receipt = read_step_receipt(connection, &command.to_string())?;
                    Ok::<_, PortError>((answer, receipt))
                })
                .await?;
            let receipt = match recovered {
                (Some(end), _) => return Ok(Some(end)),
                (None, None) => return Ok(None),
                (None, Some((_, true))) => return Ok(Some(StepToolCallEnd::Unknown)),
                (None, Some((receipt, false))) => receipt,
            };
            if receipt.run_id != call.run_id {
                return Err("This tool call belongs to a different workflow agent.".into());
            }
            // The restart sweep owns a connected command with a durable cancellation.
            // Its authority survives the caller, and a replay cannot start a second poll.
            if target.caller.is_some() && (receipt.cancel_requested || receipt.session_stopped) {
                return Ok(Some(StepToolCallEnd::Unknown));
            }
            let client = &self.caller.client;
            let mut standing = McpStandingConnection::already_closed(client.stopping.clone());
            if let Some(task) = &receipt.task
                && task.endpoint.is_address()
                && task.server_name == call.server
            {
                let key = workflow_key(call, target);
                let feed = client.standing_for(key.clone());
                let _tracked = feed.track();
                let open = async {
                    let mut approval = inventory.workflow_tool_approval(target, &call.tool).await?;
                    self.open(key, &feed, target, &mut approval, false).await
                };
                let opened = self
                    .before_dispatch(&feed, call, target.caller, pin!(open))
                    .await?;
                match opened {
                    // We already have the prior receipt. Canceling this read
                    // cannot prove that the original call was canceled.
                    Break(StepToolCallEnd::Canceled) => return Ok(Some(StepToolCallEnd::Unknown)),
                    Break(end) => return Ok(Some(end)),
                    // Never send the saved id to a different endpoint or task protocol.
                    Continue(_) if feed.live(&task.endpoint, task.mcp_task_generation).is_ok() => {
                        standing = feed;
                    }
                    Continue(_) => {}
                }
            }
            if let Some(caller) = target.caller {
                caller.admit()?;
            }
            let contact = watch::Sender::new(McpTaskContact::Reached);
            let answer = self
                .caller
                .dispatch
                .resume(&standing, receipt, &contact, &call.cancel)
                .await;
            finish(answer, call, Some(target)).await.map(Some)
        }
        .boxed()
    }
}

/// The step's end of a tool call's end: unknown when the session closed under the call, or the
/// server lost its task or the input it waited on.
impl From<McpToolCallEnd> for StepToolCallEnd {
    fn from(end: McpToolCallEnd) -> Self {
        match end {
            McpToolCallEnd::Answered { result } => Self::Answered { result },
            McpToolCallEnd::Failed { error } => Self::Failed { error },
            McpToolCallEnd::Canceled => Self::Canceled,
            McpToolCallEnd::TaskUnknown { .. }
            | McpToolCallEnd::InvalidResult
            | McpToolCallEnd::ConnectionClosed
            | McpToolCallEnd::InputLost => Self::Unknown,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::json;
    use sidekicks_contracts::run::id::RunId;
    use sidekicks_contracts::wire::id::mint_uuid_v7;
    use sidekicks_contracts::wire::text::FreeFormText;
    use sidekicks_workflow::engine::ports::tool_call::{
        StepToolCall, StepToolCallEnd, ToolCommandId,
    };
    use tokio_util::sync::CancellationToken;

    use super::McpStepToolCaller;
    use crate::client::dispatch::tests::{Fixture, StoredReceipt, task_server};
    use crate::client::tasks::McpToolCallEnd;
    use crate::client::test_server::{
        Reply, method_not_found, text_result, tracked_end, v1_status_reply,
    };

    // Mutations: leave out the end's write; take the step's result from another arm; or map the
    // client's stop to an error.
    #[tokio::test(start_paused = true)]
    async fn a_steps_call_returns_the_answer_and_completes_its_receipt_and_a_stop_ends_it() {
        let fixture = Fixture::new().await;
        // Held, so the server answers for the whole call.
        let _connected = fixture
            .connect(task_server(|method, _| match method {
                "tasks/get" => v1_status_reply("completed"),
                "tasks/result" => Reply::Answer(json!({ "result": text_result("tracked") })),
                _ => method_not_found(),
            }))
            .await;
        let caller =
            McpStepToolCaller::new(Arc::clone(&fixture.client), Arc::clone(&fixture.dispatch));
        let step_call = |command_id: &str| StepToolCall {
            session_id: fixture.session_id,
            run_id: RunId::try_from(mint_uuid_v7()).expect("a minted UUID is a run id"),
            server: fixture.name.clone(),
            tool: FreeFormText::new("track".to_owned()).expect("a short tool name"),
            arguments: None,
            command_id: ToolCommandId::Independent(command_id.to_owned()),
            cancel: CancellationToken::new(),
        };

        let standing = fixture
            .client
            .standing_connection(fixture.session_id, &fixture.name);
        let end = caller
            .dispatch_call(&standing, standing.current(), step_call("command-1"), None)
            .await
            .expect("the call ends");
        fixture.client.stop().await;
        let stopped = caller
            .dispatch_call(&standing, standing.current(), step_call("command-2"), None)
            .await
            .expect("a call the stop ends is no failure");

        let McpToolCallEnd::Answered { result } = tracked_end() else {
            panic!("the tracked end is an answer");
        };
        assert_eq!(end, StepToolCallEnd::Answered { result });
        assert_eq!(stopped, StepToolCallEnd::Stopping);
        assert_eq!(
            fixture.receipts(),
            [StoredReceipt {
                status: "completed".to_owned(),
                is_started: true,
                is_completed: true,
                task: ["task-1", "v1", "tracker", "stdio"].map(|column| Some(column.to_owned())),
            }]
        );
    }
}
