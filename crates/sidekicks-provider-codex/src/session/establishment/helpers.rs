//! A Codex helper reopened on the daemon's connection: Codex attaches a loaded helper only to the
//! connections that were open when the helper started, so the daemon's connection receives its
//! frames only after a `thread/resume` of it, which Codex accepts only once its parent is loaded.
//! A helper reopened after the adoption is registered on the session's service first, and one
//! re-attached after a restart is then bound to its child run and registered in the session's
//! routing, as an adoption restores a helper; a held helper's turn listed over at the adoption
//! ends as the daemon's.

use serde::Deserialize;
use serde_json::value::RawValue;
use sidekicks_contracts::run::id::RunId;
use sidekicks_provider::driver::run_control::ReattachedHelper;
use sidekicks_provider::usage_delta_accountant::UsageAxisCounts;

use crate::delivery::memory::{CodexBoundChildRun, CodexChildRun};
use crate::notification_routing::CodexRoutedFrames;
use crate::run::routes::{CodexHelperRoute, CodexRunRoutes};
use crate::service::supervisor::routing::CodexMultiAgentVersion;
use crate::session::calls::{CodexSessionCallDependencies, CodexSessionTask};
use crate::session::errors::CodexError;
use crate::session::history::read_codex_newest_turn;
use crate::session::history::{CodexListedTurn, read_codex_resumed_newest_turn};
use crate::session::state::CodexSessionRecord;
use crate::thread::settings::hook_rows::sends_codex_daemon_hook_rows;
use crate::thread::settings::tool_servers::CodexDaemonToolServers;
use crate::thread::view::{
    read_codex_multi_agent_version, read_thread_reading, request_thread_reading,
};
use crate::tools::CodexBuiltInAccess;
use crate::transport::connection::{CODEX_REQUEST_TIMEOUT, CodexAppServerConnection};
use crate::transport::connection::{read_codex_given_text, read_codex_object};

/// A helper Codex reopened, as its resume's reply names it.
pub(crate) struct CodexReopenedHelper {
    /// The original role recorded on the thread.
    pub(crate) role: Option<String>,
    /// Its newest turn, `None` where it holds none.
    pub(crate) newest_turn: Option<CodexListedTurn>,
    /// The model it runs on, `None` where the reply names none or a blank one.
    pub(crate) model: Option<String>,
    /// The multi-agent tools Codex reports it was started with.
    pub(crate) multi_agent_version: CodexMultiAgentVersion,
}

impl CodexReopenedHelper {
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
            role: reading.and_then(|view| view.agent_role),
            model: None,
            newest_turn,
        })
    }

    /// Reads the helper's newest turn, model and tool generation from its resume reply.
    pub(crate) fn of_reply(reply: &RawValue) -> Self {
        Self {
            role: read_thread_reading(reply).and_then(|reading| reading.agent_role),
            newest_turn: read_codex_resumed_newest_turn(reply),
            model: read_resumed_model(reply),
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
            .and_then(CodexBuiltInAccess::for_helper);
        run_routes.bind_helper_run(
            bound.child_run_id,
            CodexHelperRoute {
                session_id: record.session_id,
                thread_id: thread_id.clone(),
                binding_id: child.binding_id.clone(),
                provider_account_id: record.provider_account_id.clone(),
                tools,
                has_hooks: sends_codex_daemon_hook_rows(
                    record
                        .daemon_tool_servers
                        .as_ref()
                        .map(CodexDaemonToolServers::route),
                ) || record.service.hook_commands().is_some(),
                is_interrupted_by_daemon: false,
            },
        );
    }
    record
        .delivery
        .child_run_by_thread_id
        .insert(thread_id, child);
}

/// Restores a helper re-attached after a restart on the session's task, as an adoption restores
/// one it reopened: bound to its existing child run on the session's binding, then registered in
/// the session's routing beneath its conversation on `model`, its usage based on `prior_emitted`,
/// what was already metered on it. A helper the routing knows already is left as it is; a
/// conversation no run named a binding for binds no run; `multi_agent_version` is the tools Codex
/// reports it was started with. Answers the frames that waited for the helper.
pub(crate) async fn restore_reattached_codex_helper(
    task: &mut CodexSessionTask<'_>,
    dependencies: &CodexSessionCallDependencies,
    helper: ReattachedHelper,
    prior_emitted: UsageAxisCounts,
    model: Option<String>,
    role: Option<String>,
    multi_agent_version: CodexMultiAgentVersion,
) -> CodexRoutedFrames {
    let thread_id = helper.subagent_id.as_str().to_owned();
    if task.routing.is_helper_thread(&thread_id) {
        return CodexRoutedFrames::default();
    }
    if let Some(binding_id) = task.record.binding_id.clone() {
        let child = CodexChildRun {
            turn_cap: task
                .record
                .thread_settings
                .helper_definition(role.as_deref())
                .and_then(|agent| agent.turn_cap),
            role,
            bound: Some(CodexBoundChildRun {
                turn_number: None,
                child_run_id: helper.run_id,
                parent_run_id: helper.parent_run_id,
                start_row_event_id: None,
            }),
            agent_id: task.record.lead_agent_id,
            binding_id,
            subagent_id: helper.subagent_id,
            parent_tool_call_id: None,
            parent_thread_id: helper.parent_subagent_id.map_or_else(
                || task.record.thread_id.clone(),
                |parent| parent.as_str().to_owned(),
            ),
            multi_agent_version,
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
            model,
        )
        .await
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
