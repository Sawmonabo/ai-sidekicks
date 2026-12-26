//! The run routes of the Codex driver: which session each run's live turns are on, which run each
//! live lead turn belongs to, the runtime binding, agent and step bound each run's deliveries are
//! attributed with, the level a run alone was asked to run at, until the run ends, the
//! conversation each helper's child run runs on, until the helper ends, the run each session's
//! next turn Codex starts by itself is claimed for, until that turn starts or the claim is taken
//! back, each goal's run whose claim was taken back, until it ended, and each session whose goal
//! the driver is replacing, until the update of the goal a replace's set or put-back answered
//! arrives, or the put-back fails.

use std::collections::HashMap;
use std::pin::pin;
use std::sync::{Arc, Mutex, MutexGuard};

use serde_json::Value;
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_provider::callback_tools::tasks::BackgroundCalls;
use sidekicks_provider::driver::mcp_server::status::McpBindingLifetime;
use sidekicks_std::keyed_lock::{KeyHold, KeyedLock};
use sidekicks_std::mutex_lock::lock;
use tokio::sync::Notify;

use crate::goals::HeldGoal;
use crate::hooks::call_checks::CodexHookCallRun;
use crate::hooks::pause::PauseState;
use crate::permission_level::CodexApprovalPolicy;
use crate::session::errors::CodexError;
use crate::session::state::CodexSessionRecord;
use crate::tools::CodexBuiltInAccess;

/// The binding a run's deliveries go on, the agent whose run it is, and the bound on the steps
/// one of its turns may take.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CodexRunBinding {
    /// The session.
    pub(crate) session_id: SessionId,
    /// The binding.
    pub(crate) binding_id: RuntimeBindingId,
    /// The agent.
    pub(crate) agent_id: AgentId,
    /// The session's `Max steps per turn` as the run started, `None` where none is set.
    pub(crate) step_bound: Option<SafeInt<1>>,
}

/// The conversation a helper's child run runs on, and whether the daemon interrupted it, so the
/// helper's end can say it is that interrupt's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CodexHelperRoute {
    /// The tool table the helper inherited, if this daemon witnessed it.
    pub(crate) mcp_generation: Option<McpBindingLifetime>,
    /// The conversation's approval policy when this helper started.
    pub(crate) approval_policy: CodexApprovalPolicy,
    /// The session the helper runs in.
    pub(crate) session_id: SessionId,
    /// The role observed when Codex registered this helper.
    pub(crate) role: Option<String>,
    /// A helper can authorize work only while it owns this admitted run.
    pub(crate) admission: Option<McpBindingLifetime>,
    /// The helper's own conversation, which its turns run on.
    pub(crate) thread_id: String,
    /// The provider turn confirmed by the start event or by the resume reply.
    pub(crate) turn_id: Option<String>,
    /// The binding the helper's first held call reports its pause on.
    pub(crate) binding_id: RuntimeBindingId,
    /// The account on which the helper started.
    pub(crate) provider_account_id: ProviderAccountId,
    /// The helper role's built-ins, independent of its lead's picks.
    pub(crate) tools: Option<CodexBuiltInAccess>,
    /// Whether the helper can reach the daemon's pre-tool and post-tool hooks.
    pub(crate) has_hooks: bool,
    /// Whether the daemon's interrupt is stopping the helper's turn.
    pub(crate) is_interrupted_by_daemon: bool,
}

/// A change of a session's goal the driver is making, a set or a replace: the clear a replace
/// sends first draws no row, nor does an update of a goal whose objective is one of
/// `absorbed_objectives`; the update carrying `awaited_goal`, the goal the set or put-back
/// answered, settles as `end` says. An update of any other goal draws its row as any does.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct CodexGoalReplace {
    /// The objectives whose updates draw no row, trimmed as Codex keeps them.
    pub(crate) absorbed_objectives: Vec<String>,
    /// The goal the set or the put-back answered, once it answered and until its update went by;
    /// Codex's update carries the same value.
    pub(crate) awaited_goal: Option<HeldGoal>,
    /// What the awaited goal's update does.
    pub(crate) end: CodexGoalReplaceEnd,
}

/// What the update of a goal change's awaited goal does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CodexGoalReplaceEnd {
    /// It ends the change and draws its row: the goal changed and Codex took it.
    Drawn,
    /// It ends the change and draws no row: the old goal put back after a refused change.
    Undrawn,
    /// It draws no row and the change holds: a set waiting for its turn, which is refused and
    /// draws nothing where no turn starts.
    HeldForTurn,
}

/// The run routes of one Codex driver, shared by its sessions.
#[derive(Default)]
pub(crate) struct CodexRunRoutes {
    /// Non-lead roots and their native helpers use their own relay environment.
    pub(crate) independent_agent: Option<AgentId>,
    routes: Mutex<Routes>,
    helper_controls: KeyedLock<RunId>,
    /// The daemon's handles for tools on these runs.
    pub(crate) background_tasks: Arc<BackgroundCalls>,
    /// The paused calls and waiting steers that must end with the helper's route.
    pub(crate) helper_holds: Arc<Mutex<PauseState>>,
    /// Told each time a goal's claim on a session's next turn is let go.
    goal_turn_claims_taken: Notify,
    /// A saved hook may reach the daemon before its run or turn registration.
    pub(crate) hook_ready: Arc<Notify>,
}

// Each by run.
#[derive(Default)]
struct Routes {
    sessions: HashMap<RunId, SessionId>,
    bindings: HashMap<RunId, CodexRunBinding>,
    output_schemas: HashMap<RunId, Value>,
    helpers: HashMap<RunId, CodexHelperRoute>,
    // A provider turn id can recur on a different service.
    turn_runs: HashMap<(SessionId, String), (String, CodexHookCallRun)>,
    proxies: HashMap<SessionId, (String, std::sync::Weak<crate::mcp::proxy::CodexProxy>)>,
    // By session.
    goal_turn_claims: HashMap<SessionId, RunId>,
    goal_replaces: HashMap<SessionId, CodexGoalReplace>,
}

enum HelperLookup<'a> {
    Missing,
    Denied,
    Refused(RunId, Option<&'a str>),
    Admitted(RunId, &'a CodexHelperRoute),
}

enum HookRegistration {
    Pending(Option<RunId>),
    Denied,
    Refused(RunId),
    Ready(CodexHookCallRun),
}

/// The native turn that admitted a callback. A helper can resume under the same run id.
#[derive(PartialEq, Eq)]
pub(crate) struct CodexCallbackTurn {
    /// The gate to consult for this turn.
    pub(crate) run_id: RunId,
    turn_id: String,
    helper: Option<McpBindingLifetime>,
}

/// The exact turn's run, after waiting for registration.
pub(crate) enum CodexHookRun {
    /// The hook may run on this admitted turn.
    Admitted(RunId),
    /// Only the reason for refusing this helper's own run may be read.
    Refused(RunId),
}

impl Routes {
    fn bind_proxy(&mut self, record: &CodexSessionRecord) {
        if let Some(proxy) = record.mcp_proxy() {
            self.proxies.insert(
                record.session_id,
                (record.thread_id.clone(), Arc::downgrade(proxy)),
            );
        } else {
            self.proxies.remove(&record.session_id);
        }
    }

    // The first turn can arrive while a control resolves attachments. Keep
    // the original admission and any turn already known to the caller.
    fn controlled_helper(
        &self,
        run_id: RunId,
        target: &CodexHelperRoute,
    ) -> Option<&CodexHelperRoute> {
        let HelperLookup::Admitted(id, route) =
            self.helper_on(target.session_id, &target.thread_id)
        else {
            return None;
        };
        (id == run_id
            && route.binding_id == target.binding_id
            && route.admission == target.admission
            && (target.turn_id.is_none() || route.turn_id == target.turn_id))
            .then_some(route)
    }

    // Check the whole conversation before looking at the turn. A second run or a
    // refused run retained to absorb frames must never grant access to this thread.
    fn helper_on(&self, session_id: SessionId, thread_id: &str) -> HelperLookup<'_> {
        let mut matching = self
            .helpers
            .iter()
            .filter(|(_, helper)| helper.session_id == session_id && helper.thread_id == thread_id);
        let Some((&run_id, route)) = matching.next() else {
            return HelperLookup::Missing;
        };
        if matching.next().is_some() {
            return HelperLookup::Denied;
        }
        if !route
            .admission
            .as_ref()
            .is_some_and(McpBindingLifetime::is_current)
        {
            return HelperLookup::Refused(run_id, route.turn_id.as_deref());
        }
        HelperLookup::Admitted(run_id, route)
    }

    fn lead_turns<'a>(
        &'a self,
        session: SessionId,
        thread: &'a str,
    ) -> impl Iterator<Item = (&'a str, RunId)> {
        self.turn_runs
            .iter()
            .filter_map(move |((id, turn), (name, owner))| {
                (*id == session && name == thread).then_some((turn.as_str(), owner.run_id))
            })
    }

    fn hook_registration(
        &self,
        session_id: SessionId,
        thread_id: &str,
        turn_id: Option<&str>,
    ) -> HookRegistration {
        let lead = turn_id
            .and_then(|turn| self.turn_runs.get(&(session_id, turn.to_owned())))
            .filter(|(thread, _)| thread == thread_id);
        match self.helper_on(session_id, thread_id) {
            HelperLookup::Refused(run_id, Some(current))
                if lead.is_none() && !current.trim().is_empty() && turn_id == Some(current) =>
            {
                HookRegistration::Refused(run_id)
            }
            HelperLookup::Denied | HelperLookup::Refused(..) => HookRegistration::Denied,
            HelperLookup::Admitted(run_id, route) => {
                if lead.is_some() {
                    return HookRegistration::Denied;
                }
                if let Some(turn) = turn_id {
                    let Some(current) = route.turn_id.as_deref() else {
                        return HookRegistration::Pending(Some(run_id));
                    };
                    if current != turn {
                        return HookRegistration::Denied;
                    }
                }
                HookRegistration::Ready(CodexHookCallRun {
                    approval_policy: route.approval_policy,
                    session_id,
                    run_id,
                    tools: route.tools,
                })
            }
            HelperLookup::Missing => {
                let Some((_, run)) = lead else {
                    return HookRegistration::Pending(None);
                };
                match self.bindings.get(&run.run_id) {
                    Some(binding) if binding.session_id == session_id => {
                        HookRegistration::Ready(*run)
                    }
                    Some(_) => HookRegistration::Denied,
                    None => HookRegistration::Pending(Some(run.run_id)),
                }
            }
        }
    }
}

impl CodexRunRoutes {
    /// Routes the daemon's background tasks to their original runs.
    pub(crate) fn new(
        background_tasks: Arc<BackgroundCalls>,
        independent_agent: Option<AgentId>,
    ) -> Self {
        Self {
            independent_agent,
            background_tasks,
            ..Self::default()
        }
    }

    /// Routes a run to the session one of its turns just started on.
    pub(crate) fn bind_run(&self, run_id: RunId, session_id: SessionId) {
        self.lock().sessions.insert(run_id, session_id);
    }

    /// Records the binding a run's deliveries go on, before its first turn is sent; it stays
    /// until the run ends, through every turn the run takes.
    pub(crate) fn bind_run_delivery(&self, run_id: RunId, binding: CodexRunBinding) {
        self.lock().bindings.insert(run_id, binding);
        self.hook_ready.notify_waiters();
    }

    /// Reopen a held lead's delivery only if no other owner replaced it.
    pub(crate) fn resume_run(&self, run_id: RunId, expected: &CodexRunBinding) -> bool {
        let mut routes = self.lock();
        if routes
            .sessions
            .get(&run_id)
            .is_some_and(|id| *id != expected.session_id)
            || routes
                .bindings
                .get(&run_id)
                .is_some_and(|binding| binding != expected)
        {
            return false;
        }
        routes.sessions.insert(run_id, expected.session_id);
        routes.bindings.insert(run_id, expected.clone());
        drop(routes);
        self.hook_ready.notify_waiters();
        true
    }

    /// The binding a run's deliveries go on, or `None` once the run ended.
    pub(crate) fn binding_for(&self, run_id: RunId) -> Option<CodexRunBinding> {
        self.lock().bindings.get(&run_id).cloned()
    }

    /// Keeps the run's schema through pauses and retries. Codex needs it on every turn start.
    pub(crate) fn keep_output_schema(&self, run_id: RunId, schema: Value) {
        self.lock().output_schemas.insert(run_id, schema);
    }

    /// The schema requested for this run alone, if any.
    pub(crate) fn output_schema_of(&self, run_id: RunId) -> Option<Value> {
        self.lock().output_schemas.get(&run_id).cloned()
    }

    /// Forgets a run that ended, so nothing more is delivered for it.
    pub(crate) fn forget_run(&self, run_id: RunId) {
        self.forget_delivery(run_id, None);
    }

    /// A delayed failure may settle only its own still-current delivery.
    pub(crate) fn forget_delivery(&self, run_id: RunId, expected: Option<&CodexRunBinding>) {
        let mut routes = self.lock();
        if expected.is_some_and(|binding| routes.bindings.get(&run_id) != Some(binding)) {
            return;
        }
        self.background_tasks.end_run(run_id);
        routes.bindings.remove(&run_id);
        routes.output_schemas.remove(&run_id);
        drop(routes);
        self.hook_ready.notify_waiters();
    }

    /// Undo only the routes published by an adoption canceled before installation.
    pub(crate) fn withdraw_adoption(
        &self,
        expected: &CodexRunBinding,
        proxy: Option<&std::sync::Weak<crate::mcp::proxy::CodexProxy>>,
    ) {
        let mut routes = self.lock();
        let session = expected.session_id;
        if let Some(proxy) = proxy
            && routes
                .proxies
                .get(&session)
                .is_some_and(|(_, live)| live.ptr_eq(proxy))
        {
            routes.proxies.remove(&session);
        }
        let Routes {
            bindings,
            sessions,
            helpers,
            turn_runs,
            output_schemas,
            ..
        } = &mut *routes;
        turn_runs.retain(|(owner, _), (_, turn)| {
            *owner != session || bindings.get(&turn.run_id) != Some(expected)
        });
        bindings.retain(|run, binding| {
            if binding != expected {
                return true;
            }
            sessions.remove(run);
            output_schemas.remove(run);
            self.background_tasks.end_run(*run);
            false
        });
        let mut released = Vec::new();
        helpers.retain(|run, helper| {
            if helper.session_id != session || helper.binding_id != expected.binding_id {
                return true;
            }
            released.push((*run, helper.thread_id.clone()));
            self.background_tasks.end_run(*run);
            false
        });
        drop(routes);
        self.hook_ready.notify_waiters();
        for (run, thread) in released {
            lock(&self.helper_holds).forget_thread(session, &thread, run);
        }
    }

    /// Forgets every route of a run that ended with no turn of it live.
    pub(crate) fn forget_turnless_run(&self, run_id: RunId) {
        self.forget_run(run_id);
        self.lock().sessions.remove(&run_id);
    }

    /// The session a run is routed to, or `None` once its last route is retired.
    pub(crate) fn session_id_for(&self, run_id: RunId) -> Option<SessionId> {
        self.lock().sessions.get(&run_id).copied()
    }

    /// Retires one turn's route, and the run's session route only when that turn was the run's
    /// last: dropping it earlier would strand the steer and interrupt paths of the run's other
    /// live turn.
    pub(crate) fn retire_turn_route(&self, record: &mut CodexSessionRecord, turn_id: &str) {
        let Some(run_id) = record.remove_active_turn(turn_id) else {
            return;
        };
        let mut routes = self.lock();
        routes
            .turn_runs
            .remove(&(record.session_id, turn_id.to_owned()));
        if record.newest_active_turn_for_run(run_id).is_none() {
            routes.sessions.remove(&run_id);
        }
        drop(routes);
        self.hook_ready.notify_waiters();
    }

    /// Adds the live lead turn `turn_id` to `record`, the newest, and routes it to `run_id` here
    /// in the same step, so a hook call naming the turn finds its run until the route is retired.
    pub(crate) fn add_active_turn(
        &self,
        record: &mut CodexSessionRecord,
        turn_id: String,
        run_id: RunId,
    ) {
        self.bind_turn(record, &turn_id, run_id);
        record.add_active_turn(turn_id, run_id);
    }

    /// Routes the lead turn `turn_id` of `session_id`, which its record holds active, to `run_id`,
    /// until its route is retired, so a hook call naming the turn finds its run. An adoption adds
    /// its turns first and binds only the turns of a run it binds.
    pub(crate) fn bind_turn(&self, record: &CodexSessionRecord, turn_id: &str, run_id: RunId) {
        let tools = record
            .thread_settings
            .agent_settings
            .as_ref()
            .map(|settings| CodexBuiltInAccess::from_list(|name| settings.allows_tool(name)));
        let mut routes = self.lock();
        routes.bind_proxy(record);
        routes.turn_runs.insert(
            (record.session_id, turn_id.to_owned()),
            (
                record.thread_id.clone(),
                CodexHookCallRun {
                    approval_policy: record.approval_policy(),
                    session_id: record.session_id,
                    run_id,
                    tools,
                },
            ),
        );
        drop(routes);
        self.hook_ready.notify_waiters();
    }

    /// Replace the listener after an in-place resume. Only a verified rejoin can
    /// carry the same tool table to helpers known to have inherited it.
    pub(crate) fn resume_proxy(
        &self,
        record: &mut CodexSessionRecord,
        previous: Option<McpBindingLifetime>,
    ) {
        let mut routes = self.lock();
        routes.bind_proxy(record);
        self.hook_ready.notify_waiters();
        let Some((previous, proxy)) = previous.zip(record.mcp_proxy()) else {
            return;
        };
        let generation = proxy.generation();
        let delivery = &mut record.delivery;
        for child in delivery
            .child_run_by_thread_id
            .values_mut()
            .chain(delivery.resting_helper_by_thread_id.values_mut())
        {
            if child.mcp_generation.as_ref() != Some(&previous) {
                continue;
            }
            child.mcp_generation = Some(generation.clone());
            if let Some(bound) = &child.bound
                && let Some(route) = routes.helpers.get_mut(&bound.child_run_id)
                && route.mcp_generation.as_ref() == Some(&previous)
            {
                route.mcp_generation = child.mcp_generation.clone();
            }
        }
    }

    /// A session's proxy can name calls only for its lead and verified helpers.
    pub(crate) fn proxy(
        &self,
        session_id: SessionId,
        thread_id: &str,
    ) -> Option<Arc<crate::mcp::proxy::CodexProxy>> {
        let routes = self.lock();
        let (lead, proxy) = routes.proxies.get(&session_id)?;
        let proxy = proxy.upgrade()?;
        let matches = match routes.helper_on(session_id, thread_id) {
            HelperLookup::Admitted(_, helper) => {
                lead != thread_id && helper.mcp_generation.as_ref() == Some(&proxy.generation())
            }
            HelperLookup::Missing => lead == thread_id,
            HelperLookup::Denied | HelperLookup::Refused(..) => false,
        };
        matches.then_some(proxy)
    }

    /// Capture the original turn even if the request omitted it. A run with
    /// several open turns cannot fill in that omission.
    pub(crate) fn callback_turn(
        &self,
        session_id: SessionId,
        thread_id: &str,
        turn_id: Option<&str>,
    ) -> Option<CodexCallbackTurn> {
        let routes = self.lock();
        let (turn, helper) = match routes.helper_on(session_id, thread_id) {
            HelperLookup::Admitted(_, route) => {
                (route.turn_id.as_deref()?, route.admission.clone())
            }
            HelperLookup::Denied | HelperLookup::Refused(..) => return None,
            HelperLookup::Missing => {
                let turn = turn_id.or_else(|| {
                    let mut turns = routes.lead_turns(session_id, thread_id);
                    let (only, _) = turns.next()?;
                    turns.next().is_none().then_some(only)
                })?;
                (turn, None)
            }
        };
        if turn.trim().is_empty() || turn_id.is_some_and(|id| id != turn) {
            return None;
        }
        let HookRegistration::Ready(run) =
            routes.hook_registration(session_id, thread_id, Some(turn))
        else {
            return None;
        };
        Some(CodexCallbackTurn {
            run_id: run.run_id,
            turn_id: turn.to_owned(),
            helper,
        })
    }

    /// The live owner of a command. Without a turn, every lead
    /// turn must name the same run, or a single helper must own the thread.
    pub(crate) fn command_run(
        &self,
        session_id: SessionId,
        thread_id: &str,
        turn_id: Option<&str>,
    ) -> Option<RunId> {
        let routes = self.lock();
        let turn = if turn_id.is_some() {
            turn_id
        } else {
            let mut leads = routes.lead_turns(session_id, thread_id);
            match leads.next() {
                Some((turn, run)) if leads.all(|(_, other)| other == run) => Some(turn),
                Some(_) => return None,
                None => None,
            }
        };
        if turn.is_some_and(|id| id.trim().is_empty()) {
            return None;
        }
        match routes.hook_registration(session_id, thread_id, turn) {
            HookRegistration::Ready(run) => Some(run.run_id),
            HookRegistration::Pending(_)
            | HookRegistration::Denied
            | HookRegistration::Refused(_) => None,
        }
    }

    /// The calling conversation's admitted run, or `None` until uniquely bound.
    pub(crate) fn hook_run(
        &self,
        session_id: SessionId,
        thread_id: &str,
        turn_id: Option<&str>,
    ) -> Option<CodexHookCallRun> {
        match self
            .lock()
            .hook_registration(session_id, thread_id, turn_id)
        {
            HookRegistration::Ready(run) => Some(run),
            HookRegistration::Pending(_)
            | HookRegistration::Denied
            | HookRegistration::Refused(_) => None,
        }
    }

    /// Routes a helper's child run to the helper's own conversation `thread_id`, until the helper
    /// ends.
    pub(crate) fn bind_helper_run(&self, run_id: RunId, route: CodexHelperRoute) {
        self.lock().helpers.insert(run_id, route);
        self.hook_ready.notify_waiters();
    }

    /// A spawned helper can be bound before its first turn starts. Never use an
    /// earlier or later run of that same helper to answer a turn-scoped call.
    pub(crate) fn note_helper_turn(&self, run_id: RunId, turn_id: &str) {
        if let Some(route) = self.lock().helpers.get_mut(&run_id) {
            route.turn_id = Some(turn_id.to_owned());
            self.hook_ready.notify_waiters();
        }
    }

    /// Wait for the exact turn and binding. Only a confirmed refused turn can identify
    /// its own stop reason. Ambiguous or replaced registrations return `None`.
    /// The caller bounds the wait by its registration deadline and connection lifetime.
    pub(crate) async fn wait_for_hook_run(
        &self,
        session_id: SessionId,
        thread_id: &str,
        turn_id: &str,
    ) -> Option<CodexHookRun> {
        let mut expected = None;
        loop {
            let mut ready = pin!(self.hook_ready.notified());
            ready.as_mut().enable();
            match self
                .lock()
                .hook_registration(session_id, thread_id, Some(turn_id))
            {
                HookRegistration::Denied => return None,
                HookRegistration::Refused(id) => {
                    return expected
                        .is_none_or(|run| run == id)
                        .then_some(CodexHookRun::Refused(id));
                }
                HookRegistration::Ready(run) => {
                    return expected
                        .is_none_or(|id| id == run.run_id)
                        .then_some(CodexHookRun::Admitted(run.run_id));
                }
                HookRegistration::Pending(run) => {
                    if expected.is_some() && expected != run {
                        return None;
                    }
                    expected = run;
                }
            }
            ready.await;
        }
    }

    /// The native helper reached by the run, until its turn ends.
    pub(crate) fn helper_route(&self, run_id: RunId) -> Option<CodexHelperRoute> {
        self.lock().helpers.get(&run_id).cloned()
    }

    /// Revalidates a previously captured helper target after an asynchronous operation.
    pub(crate) fn controls_helper(&self, run_id: RunId, target: &CodexHelperRoute) -> bool {
        self.lock().controlled_helper(run_id, target).is_some()
    }

    /// The first active turn can be listed before its start frame arrives. A
    /// turn learned during the read must agree with the provider's answer.
    pub(super) fn controls_helper_turn(
        &self,
        run_id: RunId,
        target: &CodexHelperRoute,
        listed: &str,
    ) -> bool {
        self.lock()
            .controlled_helper(run_id, target)
            .is_some_and(|route| route.turn_id.as_deref().is_none_or(|id| id == listed))
    }

    /// A concurrent stop may still roll back its mark. Refuse a competing control
    /// immediately so a callback never waits for the operation that invoked it.
    pub(super) fn control_helper(&self, run_id: RunId) -> Result<KeyHold<'_, RunId>, CodexError> {
        self.helper_controls
            .try_acquire(run_id)
            .map_err(|_| CodexError::Transport {
                detail: "The helper is already handling a control request.".to_owned(),
                cause: None,
            })
    }

    /// Check and mark the original helper in one step. Return the prior route,
    /// including a first turn learned while the caller waited for its connection.
    pub(crate) fn begin_helper_interrupt(
        &self,
        run_id: RunId,
        target: &CodexHelperRoute,
    ) -> Option<CodexHelperRoute> {
        let mut routes = self.lock();
        routes.controlled_helper(run_id, target)?;
        let route = routes.helpers.get_mut(&run_id)?;
        let previous = route.clone();
        route.is_interrupted_by_daemon = true;
        Some(previous)
    }

    /// Clears the daemon's interrupt mark of a helper's child run whose interrupt failed, so its
    /// own end reads as its own; the route stays.
    pub(crate) fn end_helper_interrupt(&self, run_id: RunId, target: &CodexHelperRoute) {
        let mut routes = self.lock();
        if routes.controlled_helper(run_id, target).is_some()
            && let Some(route) = routes.helpers.get_mut(&run_id)
        {
            route.is_interrupted_by_daemon = false;
        }
    }

    /// Whether a helper's child run is routed to its conversation, as an adoption that reopened
    /// the helper routes it.
    pub(crate) fn has_helper_route(&self, run_id: RunId) -> bool {
        self.lock().helpers.contains_key(&run_id)
    }

    /// The unique admitted child run on this conversation, if any.
    pub(crate) fn helper_run_on(&self, session_id: SessionId, thread_id: &str) -> Option<RunId> {
        match self.lock().helper_on(session_id, thread_id) {
            HelperLookup::Admitted(id, _) => Some(id),
            HelperLookup::Missing | HelperLookup::Denied | HelperLookup::Refused(..) => None,
        }
    }

    /// Removes and answers the route of a helper's child run that ended.
    pub(crate) fn retire_helper_run(&self, run_id: RunId) -> Option<CodexHelperRoute> {
        let route = self.lock().helpers.remove(&run_id)?;
        self.hook_ready.notify_waiters();
        lock(&self.helper_holds).forget_thread(route.session_id, &route.thread_id, run_id);
        self.background_tasks.end_run(run_id);
        Some(route)
    }

    /// Claims the next turn Codex starts by itself on `session_id` for `run_id`, a goal's run
    /// whose turn Codex starts on its own once it took the goal.
    pub(crate) fn claim_goal_turn(&self, session_id: SessionId, run_id: RunId) {
        self.lock().goal_turn_claims.insert(session_id, run_id);
    }

    /// Removes and answers the run `session_id`'s next turn Codex starts by itself is claimed
    /// for: the turn's start takes it, and the goal's run takes it back once no turn came.
    pub(crate) fn take_goal_turn_claim(&self, session_id: SessionId) -> Option<RunId> {
        let taken = self.lock().goal_turn_claims.remove(&session_id);
        self.goal_turn_claims_taken.notify_waiters();
        taken
    }

    /// Answers once `session_id`'s next turn holds no goal's claim.
    pub(crate) async fn when_goal_turn_unclaimed(&self, session_id: SessionId) {
        loop {
            let mut taken = pin!(self.goal_turn_claims_taken.notified());
            // Armed before the read, so a claim let go between the two is never missed.
            taken.as_mut().enable();
            if !self.has_goal_turn_claim(session_id) {
                return;
            }
            taken.await;
        }
    }

    /// Whether a goal's run of `session_id` holds its claim on the next turn Codex starts by
    /// itself.
    pub(crate) fn has_goal_turn_claim(&self, session_id: SessionId) -> bool {
        self.lock().goal_turn_claims.contains_key(&session_id)
    }

    /// Marks `session_id`'s goal as being replaced, as `replace` says, in place of any replace
    /// marked before.
    pub(crate) fn begin_goal_replace(&self, session_id: SessionId, replace: CodexGoalReplace) {
        self.lock().goal_replaces.insert(session_id, replace);
    }

    /// Records `goal`, the goal a replace's set or put-back answered, as the update that ends
    /// `session_id`'s replace.
    pub(crate) fn await_goal_replace_update(&self, session_id: SessionId, goal: HeldGoal) {
        if let Some(replace) = self.lock().goal_replaces.get_mut(&session_id) {
            replace.awaited_goal = Some(goal);
        }
    }

    /// Settles an update of `session_id`'s goal carrying `goal` against its replace: `None` when
    /// it is not the awaited goal's, else whether it draws its row, ending the replace unless the
    /// replace holds for its turn.
    pub(crate) fn settle_awaited_goal_update(
        &self,
        session_id: SessionId,
        goal: &HeldGoal,
    ) -> Option<bool> {
        let mut routes = self.lock();
        let replace = routes.goal_replaces.get_mut(&session_id)?;
        if replace.awaited_goal.as_ref() != Some(goal) {
            return None;
        }
        let end = replace.end;
        if end == CodexGoalReplaceEnd::HeldForTurn {
            replace.awaited_goal = None;
        } else {
            routes.goal_replaces.remove(&session_id);
        }
        Some(end == CodexGoalReplaceEnd::Drawn)
    }

    /// Lets `session_id`'s set draw its row once its turn started: the update carrying `goal`
    /// ends the change and draws. `true` when Codex's own update of it already went by, so the
    /// caller hands the update to the session again.
    pub(crate) fn draw_goal_set_at_turn(&self, session_id: SessionId, goal: HeldGoal) -> bool {
        let mut routes = self.lock();
        let Some(replace) = routes.goal_replaces.get_mut(&session_id) else {
            return false;
        };
        let is_gone_by = replace.awaited_goal.is_none();
        replace.awaited_goal = Some(goal);
        replace.end = CodexGoalReplaceEnd::Drawn;
        is_gone_by
    }

    /// The replace of `session_id`'s goal the driver is making, if any.
    pub(crate) fn goal_replace(&self, session_id: SessionId) -> Option<CodexGoalReplace> {
        self.lock().goal_replaces.get(&session_id).cloned()
    }

    /// Ends `session_id`'s goal replace: the awaited goal reported its update, or the replace could
    /// wait for none.
    pub(crate) fn end_goal_replace(&self, session_id: SessionId) {
        self.lock().goal_replaces.remove(&session_id);
    }

    /// Drops every run route, turn route, helper route, binding, turn claim, goal run ending and
    /// goal replace of a session, scanning by value: the record that could enumerate them is gone
    /// or replaced by the time a sweep is owed.
    pub(crate) fn forget_run_routes(&self, session_id: SessionId) {
        let mut routes = self.lock();
        let Routes {
            sessions,
            bindings,
            output_schemas,
            helpers,
            turn_runs,
            proxies,
            goal_turn_claims,
            goal_replaces,
        } = &mut *routes;
        proxies.remove(&session_id);
        goal_turn_claims.remove(&session_id);
        self.goal_turn_claims_taken.notify_waiters();
        goal_replaces.remove(&session_id);
        sessions.retain(|_, bound_session_id| *bound_session_id != session_id);
        helpers.retain(|run, helper| {
            if helper.session_id == session_id {
                self.background_tasks.end_run(*run);
                return false;
            }
            true
        });
        turn_runs.retain(|(owner, _), _| *owner != session_id);
        bindings.retain(|run_id, binding| {
            let is_kept = binding.session_id != session_id;
            if !is_kept {
                self.background_tasks.end_run(*run_id);
                output_schemas.remove(run_id);
            }
            is_kept
        });
        drop(routes);
        self.hook_ready.notify_waiters();
        lock(&self.helper_holds).forget_session(&session_id);
    }

    fn lock(&self) -> MutexGuard<'_, Routes> {
        lock(&self.routes)
    }
}
