//! The workflow step's tool call: a step calls a tool server's tool over its session's standing
//! connection through the daemon's one dispatch, and its end is written inline.

use std::sync::Arc;

use crate::binding::declared_root;
use crate::client::connection::McpServerConnection;
use crate::client::connection::standing::{McpConnectionAbsence, McpStandingConnection};
use crate::command_receipts::read_step_receipt;
use crate::inventory_service::McpInventoryService;
use crate::sign_in::service::SignInService;
use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_contracts::mcp::server::McpApprovalMode;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_platforms::{PathRules, Spawner};
use sidekicks_provider::driver::mcp_server::resources::McpServerLaunch;
use sidekicks_provider::spawn_environment::{
    ProviderEnvironmentRequest, ReservedEnvironmentNames, SessionEnvironment,
    build_conversation_command_environment,
};
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_workflow::engine::ports::PortError;
use sidekicks_workflow::engine::ports::tool_call::StepToolTarget;
use sidekicks_workflow::engine::ports::tool_call::ToolCommandId;
use sidekicks_workflow::engine::ports::tool_call::{StepToolCall, StepToolCallEnd, StepToolCaller};
use sidekicks_workflow::secrets::redaction::RunRedaction;
use tokio::sync::watch;

use crate::client::McpClient;
use crate::client::dispatch::{
    McpCallCompletionError, McpDispatchedCall, McpToolDispatch, McpToolDispatchError,
};
use crate::client::tasks::{McpTaskContact, McpTaskDispatchIdentity, McpToolCall, McpToolCallEnd};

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

    /// Dispatches `call` and writes its end; a cancel before the call was sent ends it canceled,
    /// and the client's stop ends it stopping, writing nothing.
    pub async fn call_tool(&self, call: StepToolCall) -> Result<StepToolCallEnd, PortError> {
        self.dispatch_call(call, None).await
    }

    /// Adds the inventory and receipt reads a workflow uses to check and resume calls.
    pub fn for_workflows(
        &self,
        inventory: Arc<McpInventoryService>,
        reads: Arc<DatabaseReadPool>,
        sign_ins: Arc<SignInService>,
        spawner: Spawner,
        environment: sidekicks_platforms::LoginEnvironment,
    ) -> Arc<dyn StepToolCaller> {
        let providers = inventory.providers();
        let descriptors = providers
            .drivers()
            .map(|(id, _)| providers.descriptor(id).expect("a registered driver"))
            .collect::<Vec<_>>();
        Arc::new(WorkflowTools {
            sign_ins,
            spawner,
            environment,
            reserved: ReservedEnvironmentNames::of_providers(&descriptors),
            openings: KeyedLock::new(),
            caller: self.clone(),
            inventory,
            reads,
        })
    }

    async fn dispatch_call(
        &self,
        call: StepToolCall,
        redaction: Option<&RunRedaction>,
    ) -> Result<StepToolCallEnd, PortError> {
        let StepToolCall {
            session_id,
            run_id,
            server,
            tool,
            arguments,
            command_id,
            cancel,
        } = call;
        let standing = self.client.standing_connection(session_id, &server);
        // No workflow surface shows a task's contact, so the call publishes into its own.
        let contact = watch::Sender::new(McpTaskContact::Reached);
        let tool_call = McpToolCall {
            claimed: None,
            dispatch: McpTaskDispatchIdentity {
                command_id: command_id.to_string(),
                tool_name: tool.as_str().to_owned(),
            },
            arguments,
            run_id,
        };
        let answer = self
            .dispatch
            .call(&standing, tool_call, &contact, &cancel)
            .await;
        finish(answer, &command_id, redaction).await
    }
}

async fn finish(
    answer: Result<McpDispatchedCall, McpToolDispatchError>,
    command: &ToolCommandId,
    redaction: Option<&RunRedaction>,
) -> Result<StepToolCallEnd, PortError> {
    let mut dispatched = match answer {
        Ok(dispatched) => dispatched,
        Err(McpToolDispatchError::Canceled) => return Ok(StepToolCallEnd::Canceled),
        Err(McpToolDispatchError::ClientStopping) => return Ok(StepToolCallEnd::Stopping),
        Err(error) => return Err(error.into()),
    };
    if let ToolCommandId::Item { .. } = command
        && let Some(redaction) = redaction
        && let Ok(end) = &dispatched.end
    {
        dispatched.step_answer = command.answer(end.clone().into(), redaction);
    }
    let (end, written) = dispatched.complete().await;
    match written {
        Ok(()) | Err(McpCallCompletionError::Settled) => {}
        Err(McpCallCompletionError::ClientStopping) => return Ok(StepToolCallEnd::Stopping),
        Err(error) => return Err(error.into()),
    }
    Ok(end?.into())
}

struct WorkflowTools {
    caller: McpStepToolCaller,
    inventory: Arc<McpInventoryService>,
    reads: Arc<DatabaseReadPool>,
    sign_ins: Arc<SignInService>,
    spawner: Spawner,
    environment: sidekicks_platforms::LoginEnvironment,
    reserved: ReservedEnvironmentNames,
    openings: KeyedLock<(SessionId, String)>,
}

impl WorkflowTools {
    // Serialize startup for a session and name, releasing the lock before the call itself.
    async fn open(&self, call: &StepToolCall, target: StepToolTarget<'_>) -> Result<(), PortError> {
        let client = &self.caller.client;
        let binding = &target.binding.binding;
        let _hold = self
            .openings
            .acquire((call.session_id, call.server.as_str().to_owned()))
            .await;
        let standing = client.standing_connection(call.session_id, &call.server);
        let _tracked = standing.track();
        let distribution = sidekicks_workspace::wsl::distribution_place(target.place);
        if standing.is_closed() || standing.is_stopping() {
            return Ok(());
        }
        if let Some(connection) = standing.current()
            && !connection.service.is_closed()
        {
            if connection.scope.binding.as_ref() != Some(binding)
                || connection
                    .scope
                    .distribution
                    .as_ref()
                    .map(|(place, _)| place)
                    != distribution
            {
                return Err(
                    "A different MCP binding is active under this name in the session.".into(),
                );
            }
            return Ok(());
        }
        let providers = self.inventory.providers();
        let driver = providers.lookup(binding.provider())?;
        let descriptor = providers.descriptor(binding.provider())?;
        let guest = match distribution {
            Some(place) => Some(Arc::new(
                sidekicks_provider::wsl::prepare_home(&self.spawner, place, descriptor, None)
                    .await?,
            )),
            None => None,
        };
        let native;
        let (base, rules) = match &guest {
            Some(guest) => (guest.environment.as_slice(), PathRules::Posix),
            None => {
                native = self.environment.snapshot();
                (native.as_ref(), PathRules::NATIVE)
            }
        };
        let environment = build_conversation_command_environment(&ProviderEnvironmentRequest {
            session: SessionEnvironment {
                base,
                every_project_rows: &[],
                project_rows: target.environment_rows,
                reserved_names: &self.reserved,
                rules,
            },
            descriptor,
            deny_env_vars: &[],
            credential_homes: &[],
        })?;
        let reach = driver
            .read_mcp_server_reach(McpServerLaunch {
                binding: binding.clone(),
                root_folder: declared_root(binding).map(|root| root.path.as_str().into()),
                guest,
                working_folder: target.working_folder.to_owned(),
                environment,
            })
            .await?;
        let mut scope = client.connection_scope(call.session_id, call.server.clone());
        scope.binding = Some(binding.clone());
        let connection =
            McpServerConnection::reach(scope, reach, &self.spawner, Some(&self.sign_ins)).await?;
        client.add_connection(connection).await;
        Ok(())
    }

    // Do not open a process that outlives a canceled launch or a closed session.
    async fn ensure_open(
        &self,
        call: &StepToolCall,
        target: StepToolTarget<'_>,
    ) -> Result<Option<StepToolCallEnd>, PortError> {
        let client = &self.caller.client;
        let standing = client.standing_connection(call.session_id, &call.server);
        tokio::select! {
            biased;
            ()=client.stopping.cancelled()=>Ok(Some(StepToolCallEnd::Stopping)),
            ()=standing.closed()=>Ok(Some(StepToolCallEnd::Unknown)),
            ()=call.cancel.cancelled()=>Ok(Some(StepToolCallEnd::Canceled)),
            answer=self.open(call,target)=>answer.map(|()|None)
        }
    }
}

impl StepToolCaller for WorkflowTools {
    fn approval_mode<'call>(
        &'call self,
        target: StepToolTarget<'call>,
    ) -> BoxFuture<'call, Result<McpApprovalMode, PortError>> {
        self.inventory.workflow_tool_mode(target).boxed()
    }

    fn call_tool<'call>(
        &'call self,
        call: StepToolCall,
        target: StepToolTarget<'call>,
    ) -> BoxFuture<'call, Result<StepToolCallEnd, PortError>> {
        async move {
            if let Some(end) = self.ensure_open(&call, target).await? {
                return Ok(end);
            }
            self.caller
                .dispatch_call(call, Some(target.redaction))
                .await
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
            let recovered = self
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
            if receipt
                .task
                .as_ref()
                .is_some_and(|task| task.endpoint.is_address())
            {
                self.approval_mode(target).await?;
                if let Some(end) = self.ensure_open(call, target).await? {
                    return Ok(Some(end));
                }
            }
            let standing = self
                .caller
                .client
                .standing_connection(call.session_id, &call.server);
            // The session now reaches another address. Never send the old task id there.
            let standing = if receipt.task.as_ref().is_some_and(|task| {
                matches!(
                    standing.live(&task.endpoint),
                    Err(McpConnectionAbsence::Reconfigured)
                )
            }) {
                McpStandingConnection::already_closed(self.caller.client.stopping.clone())
            } else {
                standing
            };
            let contact = watch::Sender::new(McpTaskContact::Reached);
            let answer = self
                .caller
                .dispatch
                .resume(&standing, receipt, &contact, &call.cancel)
                .await;
            finish(answer, &call.command_id, Some(target.redaction))
                .await
                .map(Some)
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

        let end = caller
            .call_tool(step_call("command-1"))
            .await
            .expect("the call ends");
        fixture.client.stop().await;
        let stopped = caller
            .call_tool(step_call("command-2"))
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
