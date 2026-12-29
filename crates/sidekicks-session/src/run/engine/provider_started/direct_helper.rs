//! Direct input starts a new run of the selected helper. Its original parent
//! records lineage only. No live authority is taken from an ended ancestor.

use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queued::{ChildRunProvenance, ProviderChildStart};
use sidekicks_contracts::session::methods::SessionState;
use sidekicks_contracts::wire::id::{UuidText, mint_uuid_v7};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::run::delivery::{ChildRunSubagent, DirectHelperInput, DirectHelperSource};
use sidekicks_provider::runtime_binding::store::read_binding;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, text_binding,
};
use sidekicks_store::events::session::appender::SessionEventLinkage;
use sidekicks_store::events::session::read::session_read_bound;
use sidekicks_workspace::run_setup_gates::RunSetupGateError;

use super::HelperQueue;
use crate::agent_tree::can_steer_native;
use crate::agent_tree::discussion::direct_parent;
use crate::agent_tree::lookup::{helper_owner, read_helper_by_subagent_id};
use crate::agent_tree::projection::ProviderChildNodeWrite;
use crate::agent_tree::store::read_node;
use crate::interventions::store::run_at_version_statement;
use crate::run::agent::{RunAgentReader, SessionLead};
use crate::run::engine::errors::RunEngineError;
use crate::run::engine::{RunEngine, SubagentRunStart};
use crate::run::epochs::EpochBinding;
use crate::run::read::{RunStateReader, read_run_provider};
use crate::run::stored_leg::{BindingMatch, runtime_payer_guard, selected_binding_guard};

const CHECK_RECIPIENT: &str = "SELECT 1 FROM agent_tree_nodes node
            JOIN agents agent ON agent.session_id = node.session_id
            JOIN sessions session ON session.id = node.session_id
           WHERE node.child_handle = @child AND node.own_run_id = @last
             AND agent.id = @agent AND agent.updated_at = @updated
             AND agent.pending_switch IS NULL AND session.state = @active
             AND (@parent IS NULL OR node.parent_child_handle IS NULL OR EXISTS (
                 SELECT 1 FROM agent_tree_nodes parent
                  WHERE parent.session_id = node.session_id
                    AND parent.child_handle = node.parent_child_handle
                    AND parent.own_run_id = @parent))
             AND (@workflow IS NULL OR EXISTS (
                 SELECT 1 FROM run_execution_contexts held
                  WHERE held.run_id = @workflow AND held.session_id = session.id
                    AND held.released_at IS NULL AND held.workspace_id = (
                        SELECT workspace_id FROM run_execution_contexts
                         WHERE run_id = @previous)))";

impl RunEngine {
    /// Resolve the original run, native helper and current provider branch together.
    /// Only this direct input may queue beneath a resting parent. Fails before
    /// dispatch when the original checkout or the current grant no longer holds.
    pub(crate) async fn start_direct_helper(
        &self,
        binding: &EpochBinding,
        parent_run_id: RunId,
        subagent: ChildRunSubagent,
        input: DirectHelperInput,
    ) -> Result<Option<SubagentRunStart>, RunEngineError> {
        let previous = match input.source {
            DirectHelperSource::Approval(run) | DirectHelperSource::Message(run) => run,
        };
        let device = matches!(input.source, DirectHelperSource::Message(_));
        let session = input.session_id;
        let admission = self.admit_start(previous)?;
        let run_id = RunId::try_from(mint_uuid_v7()).expect("a minted UUID is a run id");
        let bound = session_read_bound(&*self.read_damaged_from_sequence, &session, None);
        let binding = binding.clone();
        let (queued, mut guards, updated, last, state) = self
            .pool
            .read(ReadLength::Short, move |reader| {
                let unavailable = || RunEngineError::Gate {
                    run_id: previous,
                    source: Box::new(RunSetupGateError::Failed(
                        "the selected helper is no longer available on this conversation".into(),
                    )),
                };
                let snapshot = reader.unchecked_transaction()?;
                let runs = RunStateReader::new(&snapshot);
                let agents = RunAgentReader::new(&snapshot);
                let provider = &binding.provider_name;
                let original = runs
                    .read_run_parentage(&previous)?
                    .filter(|run| {
                        run.session_id == session
                            && run.parent_run_id.is_some()
                            && (device || run.parent_run_id == Some(parent_run_id))
                            && run.reached_by == Some(ChildRunProvenance::ProviderSubagent)
                            && run.state.is_terminal()
                    })
                    .ok_or_else(unavailable)?;
                let helper = read_helper_by_subagent_id(
                    &snapshot,
                    session,
                    provider,
                    subagent.subagent_id.as_str(),
                )?
                .filter(|helper| {
                    helper.provider_path.is_none()
                        && helper.own_run_state.is_terminal()
                        && can_steer_native(helper.own_run_state, helper.own_run_stop_trigger)
                })
                .ok_or_else(unavailable)?;
                let node = read_node(&snapshot, &helper.child_handle)?.ok_or_else(unavailable)?;
                let (agent, handle) = agents.read_conversation_binding(&session, &previous)?;
                // A native follow-up may have placed the previous run under its
                // sender. A device message belongs under the current native parent.
                if (device
                    && (previous != node.own_run_id
                        || direct_parent(&snapshot, &node, input.agent_id, bound)?
                            != Some(parent_run_id)))
                    || handle.as_ref() != Some(&node.child_handle)
                    || node.parent_subagent_id != subagent.parent_subagent_id
                    || node.role.as_deref() != subagent.role.as_ref().map(FreeFormText::as_str)
                    || agent.agent_id != input.agent_id
                    || agent.pending_switch.is_some()
                    || agent
                        .binding
                        .provider_account_id
                        .as_ref()
                        .is_some_and(|account| *account != input.account)
                    || binding.provider_account_id != input.account
                    || agents.read_agent(&session, &binding.run_id)? != agent.agent_id
                    || helper_owner(&snapshot, session, previous, provider, bound)?
                        != Some(agent.agent_id)
                    || !agents.same_conversation(&session, &previous, &node.own_run_id)?
                {
                    return Err(unavailable());
                }
                // Check the original run, the last run owning this node and this process.
                // A new independent turn may hold a different binding on the same handle.
                let mut guards = Vec::new();
                for id in [
                    Some(previous),
                    (node.own_run_id != previous).then_some(node.own_run_id),
                    Some(binding.run_id),
                ]
                .into_iter()
                .flatten()
                {
                    let owner = read_run_provider(&snapshot, &id)?.ok_or_else(unavailable)?;
                    let runtime =
                        read_binding(&snapshot, &owner.binding_id)?.ok_or_else(unavailable)?;
                    if runtime.provider_name != *provider
                        || runtime.resume_handle.as_ref() != Some(&input.root)
                        || ((id == binding.run_id || runtime.spawn_config.is_account_pinned)
                            && runtime.spawn_config.provider_account_id != input.account)
                    {
                        return Err(unavailable());
                    }
                    if id == binding.run_id {
                        if runtime.id != binding.id {
                            return Err(unavailable());
                        }
                        let lead = SessionLead {
                            agent_id: agent.agent_id,
                            binding: agent.binding.clone(),
                        };
                        guards.push(runtime_payer_guard(
                            &session,
                            &lead,
                            bound,
                            true,
                            Some((&runtime.id, &input.account)),
                        ));
                        guards.push(selected_binding_guard(
                            &session,
                            &lead,
                            bound,
                            &runtime,
                            BindingMatch::Destination,
                        ));
                    } else {
                        let ended = runs
                            .read_run(&id)?
                            .filter(|run| run.session_id == session && run.state.is_terminal())
                            .ok_or_else(unavailable)?;
                        guards.push(run_at_version_statement(&id, ended.version));
                    }
                }
                let queued = HelperQueue {
                    session_id: session,
                    run_id,
                    parent_run_id,
                    agent_id: agent.agent_id,
                    account: input.account,
                    provider_child: ProviderChildStart {
                        child_handle: node.child_handle,
                        provider: provider.clone(),
                        subagent_id: node.subagent_id,
                        parent_subagent_id: node.parent_subagent_id,
                        parent_child_handle: node.parent_child_handle,
                        name: None,
                        role: None,
                        provider_path: None,
                        ask: None,
                        model_id: subagent.model_id,
                        effort: subagent.effort,
                        setting_sources: subagent.setting_sources,
                        start_call_id: None,
                    },
                };
                Ok::<_, RunEngineError>((
                    queued,
                    guards,
                    agent.updated_at,
                    node.own_run_id,
                    original.state,
                ))
            })
            .await?;
        let mut context = self.read_retained_context(session, previous, state).await?;
        let workflow = context
            .parent_run
            .and_then(|parent| parent.workflow_run_id)
            .map(|id| id.text());
        // Race a newer turn, handover or workflow release on the writer. A
        // workflow's grant ends with its checkout, even in a shared workspace.
        guards.push(WriteStatement {
            sql: CHECK_RECIPIENT.into(),
            bindings: StatementBindings::Named(vec![
                text_binding("@child", queued.provider_child.child_handle.as_str()),
                text_binding("@last", last.text().as_str()),
                nullable_text_binding(
                    "@parent",
                    device
                        .then_some(parent_run_id.text())
                        .as_ref()
                        .map(UuidText::as_str),
                ),
                text_binding("@agent", queued.agent_id.text().as_str()),
                text_binding("@updated", &updated),
                text_binding("@active", <&'static str>::from(SessionState::Active)),
                nullable_text_binding("@workflow", workflow.as_ref().map(UuidText::as_str)),
                text_binding("@previous", previous.text().as_str()),
            ]),
            expected_row_count: Some(1),
        });
        let append = queued.append(ProviderChildNodeWrite::BindNewestRun, &WireInstant::now())?;
        guards.extend(append.statements);
        self.appender
            .append(
                append.draft,
                SessionEventLinkage {
                    transactional_prelude: guards,
                    occurred_at: append.occurred_at,
                    ..SessionEventLinkage::default()
                },
            )
            .await?;
        context.run_id = run_id;
        self.admit_queued_helper(admission, run_id, || Ok(context))
            .await
    }
}
