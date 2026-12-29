//! A Codex helper reopened on the daemon's connection: Codex attaches a loaded helper only to the
//! connections that were open when the helper started, so the daemon's connection receives its
//! frames only after a `thread/resume` of it, which Codex accepts only once its parent is loaded.
//! A helper reopened after the adoption is registered on the session's service first, and one
//! re-attached after a restart is then bound to its child run and registered in the session's
//! routing, as an adoption restores a helper; a held helper's turn listed over at the adoption
//! ends as the daemon's. A later native message can also identify a cold helper
//! Codex itself reloaded. Its first new turn goes through normal admission.

use std::collections::HashSet;
use std::sync::Arc;

use serde::Deserialize;
use serde_json::value::RawValue;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::subagent::SubagentId;
use sidekicks_provider::driver::run_control::ReattachedHelper;
use sidekicks_provider::usage_delta_accountant::UsageAxisCounts;

use crate::delivery::children::CodexHelperSettings;
use crate::delivery::children::later_runs::HelperReceipt;
use crate::delivery::frames::CodexFrameDelivery;
use crate::delivery::memory::{CodexBoundChildRun, CodexChildRun, HelperAdmission};
use crate::notification_routing::{CodexRoutedFrames, CodexSessionRouting};
use crate::run::routes::{CodexHelperRoute, CodexRunRoutes};
use crate::service::supervisor::CodexService;
use crate::service::supervisor::routing::CodexMultiAgentVersion;
use crate::session::calls::{CodexSessionCallDependencies, CodexSessionTask, call_codex_session};
use crate::session::controls::IdleConversation;
use crate::session::errors::CodexError;
use crate::session::establishment::adoption::registration::Reservation;
use crate::session::establishment::mcp_read::CodexCall;
use crate::session::history::read_codex_newest_turn;
use crate::session::history::{CodexListedTurn, read_codex_resumed_newest_turn};
use crate::session::inbound::{CodexHelperReopen, CodexSessionCall};
use crate::session::state::CodexSessionRecord;
use crate::thread::view::{
    CodexThreadStatus, read_codex_multi_agent_version, read_thread_reading, request_thread_reading,
};
use crate::tools::CodexToolAccess;
use crate::transport::connection::{CODEX_REQUEST_TIMEOUT, CodexAppServerConnection};
use crate::transport::connection::{read_codex_given_text, read_codex_object};

/// A helper Codex reopened, as its resume's reply names it.
pub(crate) struct CodexReopenedHelper {
    /// The original role recorded on the thread.
    pub(crate) role: Option<String>,
    /// Its newest turn, `None` where it holds none.
    pub(crate) newest_turn: Option<CodexListedTurn>,
    /// Settings on the reopened conversation.
    pub(crate) settings: CodexHelperSettings,
    /// The multi-agent tools Codex reports it was started with.
    pub(crate) multi_agent_version: CodexMultiAgentVersion,
}

impl CodexReopenedHelper {
    /// Retain this child's recorded V1 default when the provider omits it.
    pub(super) fn effective_role(&self, recorded: Option<&str>) -> Option<String> {
        crate::session::helper_roles::effective_role(
            self.multi_agent_version,
            self.role.as_deref(),
            recorded,
        )
        .map(str::to_owned)
    }

    /// Reads the newest turn and role of an unloaded helper without starting a conversation.
    pub(super) async fn read_unloaded(
        connection: &CodexAppServerConnection,
        thread_id: &str,
    ) -> Result<Self, CodexError> {
        let newest_turn = read_codex_newest_turn(connection, thread_id).await?;
        let reading = request_thread_reading(connection, thread_id, CODEX_REQUEST_TIMEOUT).await?;
        Ok(Self {
            multi_agent_version: reading
                .as_ref()
                .map_or(CodexMultiAgentVersion::V1, |view| view.multi_agent_version),
            settings: reading
                .as_ref()
                .map_or_else(CodexHelperSettings::default, CodexHelperSettings::read),
            role: reading.and_then(|view| view.agent_role),
            newest_turn,
        })
    }

    /// Reads the helper's newest turn, model and tool generation from its resume reply.
    pub(crate) fn of_reply(reply: &RawValue) -> Self {
        let reading = read_thread_reading(reply);
        let settings = if let Some(model) = read_resumed_model(reply) {
            let effort =
                crate::thread::view::read_thread_reasoning_effort(reply, &model).or_else(|| {
                    reading
                        .as_ref()
                        .filter(|r| r.model.as_ref() == Some(&model))?
                        .reasoning_effort
                        .clone()
                });
            CodexHelperSettings::configured(Some(model), effort)
        } else {
            reading
                .as_ref()
                .map_or_else(CodexHelperSettings::default, CodexHelperSettings::read)
        };
        Self {
            role: reading.and_then(|reading| reading.agent_role),
            newest_turn: read_codex_resumed_newest_turn(reply),
            settings,
            multi_agent_version: read_codex_multi_agent_version(reply),
        }
    }
}

/// Records `child` as the helper's on its conversation `thread_id`, so its rows and asks land on
/// its child run and its end completes it, and routes a bound child run to the conversation, which
/// an interrupt of the run reaches.
pub(crate) fn bind_codex_helper_run(
    record: &mut CodexSessionRecord,
    run_routes: &CodexRunRoutes,
    thread_id: String,
    child: CodexChildRun,
) {
    if let Some(bound) = &child.bound {
        let tools = record
            .thread_settings
            .helper_definition(child.role.as_deref())
            .and_then(CodexToolAccess::for_helper);
        run_routes.bind_helper_run(
            bound.child_run_id,
            CodexHelperRoute {
                multi_agent_version: child.multi_agent_version,
                mcp_generation: child.mcp_generation.clone(),
                approval_policy: record.approval_policy(),
                session_id: record.session_id,
                role: child.role.clone(),
                admission: child
                    .admission
                    .as_ref()
                    .filter(|admission| admission.run_id == bound.child_run_id)
                    .map(HelperAdmission::lifetime),
                thread_id: thread_id.clone(),
                turn_id: child.hook_turn_id.clone(),
                binding_id: child.binding_id.clone(),
                provider_account_id: record.provider_account_id.clone(),
                tools,
                has_hooks: record.has_tool_hooks(),
                is_interrupted_by_daemon: false,
            },
        );
    }
    record
        .delivery
        .child_run_by_thread_id
        .insert(thread_id, child);
}

impl CodexSessionRecord {
    /// A restored conversation retains its role and limits. Only a live run can
    /// supply an admission and a turn. No restore proves the inherited tool table.
    pub(super) fn restored_helper(
        &self,
        binding_id: RuntimeBindingId,
        subagent_id: SubagentId,
        role: Option<String>,
        parent_thread_id: String,
        multi_agent_version: CodexMultiAgentVersion,
    ) -> CodexChildRun {
        CodexChildRun {
            mcp_generation: None,
            admission: None,
            hook_turn_id: None,
            turn_cap: self
                .thread_settings
                .helper_definition(role.as_deref())
                .and_then(|agent| agent.turn_cap),
            role,
            bound: None,
            agent_id: self.lead_agent_id,
            binding_id,
            subagent_id,
            parent_tool_call_id: None,
            parent_thread_id,
            multi_agent_version,
        }
    }
}

/// Reattaches a helper to its existing run with the role, turn and model from the
/// reopen reply. Previously metered usage stays charged. A known helper is left alone
/// and a session without a binding cannot authorize a helper run. Returns held frames.
pub(crate) async fn restore_reattached_codex_helper(
    task: &mut CodexSessionTask<'_>,
    dependencies: &CodexSessionCallDependencies,
    helper: ReattachedHelper,
    prior_emitted: UsageAxisCounts,
    reopened: CodexReopenedHelper,
) -> CodexRoutedFrames {
    let role = reopened.effective_role(helper.role.as_deref());
    let CodexReopenedHelper {
        settings,
        role: _,
        newest_turn,
        multi_agent_version,
    } = reopened;
    let thread_id = helper.subagent_id.as_str().to_owned();
    if task.routing.is_helper_thread(&thread_id) {
        return CodexRoutedFrames::default();
    }
    if let Some(binding_id) = task.record.binding_id.clone() {
        let child = CodexChildRun {
            admission: Some(HelperAdmission::new(helper.run_id)),
            hook_turn_id: newest_turn.map(|turn| turn.id),
            bound: Some(CodexBoundChildRun {
                turn_number: None,
                child_run_id: helper.run_id,
                parent_run_id: helper.parent_run_id,
                start_row_event_id: None,
            }),
            ..task.record.restored_helper(
                binding_id,
                helper.subagent_id,
                role,
                helper.parent_subagent_id.map_or_else(
                    || task.record.thread_id.clone(),
                    |parent| parent.as_str().to_owned(),
                ),
                multi_agent_version,
            )
        };
        bind_codex_helper_run(
            task.record,
            &dependencies.runs.run_routes,
            thread_id.clone(),
            child,
        );
    }
    task.routing
        .restore_helper_thread(
            &dependencies.forks.delivery,
            task.record,
            thread_id,
            prior_emitted,
            settings,
        )
        .await
}

impl IdleConversation {
    /// Verify native ancestry on this dial before restoring a resting helper's
    /// subscription. Reject a cycle, another root or a thread without direct input.
    pub(crate) async fn reopen_helper(&self, service: &CodexService) -> Result<(), CodexError> {
        let detail = "This Sidekick does not belong to the open conversation.";
        let changed = || CodexError::Transport {
            detail: detail.to_owned(),
            cause: None,
        };
        let call = CodexCall::new(service, &self.provider_account_id, &self.connection)?;
        self.hook_admission.verify(service)?;
        let payer = call.hold()?;
        let mut seen = HashSet::new();
        let mut parent = None;
        let mut current = self.thread_id.clone();
        tokio::time::timeout(CODEX_REQUEST_TIMEOUT, async {
            while current != self.root_thread_id {
                if !seen.insert(current.clone()) {
                    return Err(changed());
                }
                let next =
                    request_thread_reading(&self.connection, &current, CODEX_REQUEST_TIMEOUT)
                        .await?
                        .filter(|thread| {
                            thread.id.as_ref() == Some(&current)
                                && (current != self.thread_id
                                    || (thread.can_accept_direct_input
                                        && thread.status != Some(CodexThreadStatus::Active)
                                        && thread.multi_agent_version
                                            == CodexMultiAgentVersion::V1))
                        })
                        .and_then(|thread| thread.spawned_by)
                        .ok_or_else(changed)?;
                if current == self.thread_id {
                    parent = Some(next.clone());
                }
                current = next;
            }
            Ok::<_, CodexError>(())
        })
        .await
        .map_err(|error| CodexError::transport_failure(detail, error))??;
        call.check()?;
        drop(payer);
        let parent = parent.ok_or_else(changed)?;
        call_codex_session(&self.inbound, |reply| CodexSessionCall::ReopenThread {
            thread_id: self.thread_id.clone(),
            source: CodexHelperReopen::Direct {
                parent,
                root: self.root_thread_id.clone(),
                account: self.provider_account_id.clone(),
                connection: Arc::clone(&self.connection),
            },
            reply,
        })
        .await??;
        Ok(())
    }
}

impl CodexSessionRouting {
    /// Direct input may be the first use of a helper after a daemon restart.
    /// Restore only its idle route and meter. The child admission still checks
    /// the exact owner, run, payer, role and conversation before sending.
    pub(in crate::session) async fn restore_direct_helper(
        &mut self,
        record: &mut CodexSessionRecord,
        dependencies: &CodexSessionCallDependencies,
        thread: String,
        parent: String,
        reply: &RawValue,
    ) -> CodexRoutedFrames {
        let routes = &dependencies.runs.run_routes;
        if self.is_helper_thread(&thread) || self.gate().is_intended_close_signaled() {
            return CodexRoutedFrames::default();
        }
        let (Some(binding), Some(tree), Ok(id)) = (
            record.binding_id.clone(),
            routes.helper_tree(),
            SubagentId::new(thread.clone()),
        ) else {
            return CodexRoutedFrames::default();
        };
        let reopened = CodexReopenedHelper::of_reply(reply);
        let Ok(Some(helper)) = tree
            .helper_by_subagent_id(
                record.session_id,
                crate::DESCRIPTOR.provider_id(),
                thread.clone(),
            )
            .await
        else {
            return CodexRoutedFrames::default();
        };
        if helper.subagent_id != thread
            || !helper.own_run_state.is_terminal()
            || helper.provider_path.is_some()
            || reopened.multi_agent_version != CodexMultiAgentVersion::V1
        {
            return CodexRoutedFrames::default();
        }
        let Some(prior) = routes.helper_usage(record.session_id, &thread).await else {
            return CodexRoutedFrames::default();
        };
        let role = reopened.effective_role(helper.role.as_deref());
        let child = record.restored_helper(binding, id, role, parent, reopened.multi_agent_version);
        record
            .delivery
            .resting_helper_by_thread_id
            .insert(thread.clone(), child);
        self.restore_helper_thread(
            &dependencies.forks.delivery,
            record,
            thread,
            prior,
            reopened.settings,
        )
        .await
    }

    /// Restore routing for a helper the provider contacted after restart. Its parent
    /// can report a queued message too, so leave it resting until its own turn starts.
    /// Never reopen the thread or inherit the ended run's tool or hook permissions.
    pub(crate) async fn restore_recipient(
        &mut self,
        delivery: &CodexFrameDelivery,
        record: &mut CodexSessionRecord,
        receipt: HelperReceipt,
    ) -> CodexRoutedFrames {
        let HelperReceipt {
            thread,
            path,
            message,
        } = receipt;
        let carrier = &message.carrier;
        if self.is_metered_thread(&thread)
            || self.gate().is_intended_close_signaled()
            || carrier.session_id != record.session_id
            || carrier.agent_id != record.lead_agent_id
        {
            return CodexRoutedFrames::default();
        }
        let Ok(connection) = record.service.connection() else {
            return CodexRoutedFrames::default();
        };
        let Some((helper, prior)) = delivery
            .dependencies
            .run_routes
            .resting_helper(carrier, &thread)
            .await
        else {
            return CodexRoutedFrames::default();
        };
        if !record
            .service
            .registered_on(&record.inbound, &message.sender_thread_id)
            || helper.subagent_id.as_str() != thread
            || path
                .as_ref()
                .is_some_and(|target| Some(target) != helper.provider_path.as_ref())
        {
            return CodexRoutedFrames::default();
        }
        let Ok(_payer) = record
            .service
            .hold_existing_payer(&record.provider_account_id, &connection)
        else {
            return CodexRoutedFrames::default();
        };
        // A native reload attaches the listener. Claim only its queue, releasing any
        // frames that arrived before the sender's receipt.
        match Reservation::restore_helper(record, &connection, &thread) {
            Ok(Some(reservation)) => reservation.commit(),
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(%thread, %error, "could not route the Codex message recipient");
                return CodexRoutedFrames::default();
            }
        }
        let child = record.restored_helper(
            carrier.binding_id.clone(),
            helper.subagent_id,
            helper.role,
            message.sender_thread_id.clone(),
            if helper.provider_path.is_some() {
                CodexMultiAgentVersion::V2
            } else {
                CodexMultiAgentVersion::V1
            },
        );
        record
            .delivery
            .resting_helper_by_thread_id
            .insert(thread.clone(), child);
        record
            .delivery
            .helper_message_by_thread_id
            .insert(thread.clone(), message);
        self.restore_helper_thread(
            delivery,
            record,
            thread,
            prior,
            CodexHelperSettings::default(),
        )
        .await
    }
}

/// Orders `helpers` so each comes after the listed helper whose run is its parent run, otherwise
/// keeping their order. Each pass moves every helper whose parent run is no longer waiting, so it
/// takes at most as many passes as helpers; a cycle keeps the rest in their order.
pub(crate) fn order_parents_first<T>(
    helpers: Vec<T>,
    run_id: impl Fn(&T) -> RunId,
    parent_run_id: impl Fn(&T) -> Option<RunId>,
) -> Vec<T> {
    let mut ordered = Vec::with_capacity(helpers.len());
    let mut waiting = helpers;
    while !waiting.is_empty() {
        let waiting_run_ids: Vec<RunId> = waiting.iter().map(&run_id).collect();
        let (ready, held): (Vec<T>, Vec<T>) = waiting.into_iter().partition(|helper| {
            parent_run_id(helper).is_none_or(|parent| !waiting_run_ids.contains(&parent))
        });
        if ready.is_empty() {
            ordered.extend(held);
            break;
        }
        ordered.extend(ready);
        waiting = held;
    }
    ordered
}

// The model a `thread/resume` reply names.
fn read_resumed_model(reply: &RawValue) -> Option<String> {
    #[derive(Deserialize)]
    struct ResumeModel {
        model: Option<Box<RawValue>>,
    }
    read_codex_object::<ResumeModel>(reply.get())?
        .model
        .as_deref()
        .and_then(read_codex_given_text)
}
