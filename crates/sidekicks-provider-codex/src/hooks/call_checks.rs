//! The daemon's own checks on a tool call at Codex's pre-tool hook, answered ahead of the pauses:
//!
//! - an agent whose list omits the patch tool cannot call it directly or through the shell;
//! - a command that starts a provider's background work is refused at every level, the levels
//!   where Codex never asks included, read through `sh -c` and `eval` as the asks are;
//! - a call of a run at its token limit or its helper turn cap is denied, so the run stops there
//!   and reports what it has;
//! - Codex can retain an allow after a revocation or a change of binding. The approval pipeline
//!   rechecks those calls under a `hook:` request id. A change is held if any file needs a recheck.
//!   A turn that never asks refuses such a call without a card.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

use futures::FutureExt;
use futures::future::BoxFuture;
use serde::Deserialize;
use serde_json::Value;
use sidekicks_contracts::approval::RememberedScopeKind;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_platforms::resolve_path_against;
use sidekicks_policy::shell_commands::reading_bound::ShellLineReadingBound;
use sidekicks_policy::shell_commands::unwrap_shell_command_line;
use sidekicks_policy::tool_call_approval::ASKING_TOOL_REFUSAL;
use sidekicks_provider::background_work::{BackgroundWorkForms, refuse_shell_command};
use sidekicks_provider::port::agent_tree_lookup::AgentTreeLookup;
use sidekicks_provider::port::permission_ask::{
    CommandSyntax, DISABLED_TOOL_REFUSAL, McpToolAsk, McpToolDecision, PermissionAskPort,
    ProviderAskAction, ProviderPermissionAsk, ProviderPermissionAskWithdrawal,
};
use sidekicks_provider::port::session_rules::{SessionRuleCheck, SessionRulePort};
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::port_registration::PortRegistration;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::hooks::server::{CodexHookAnswer, CodexHookAnswerer, CodexHookEvent, CodexHookInput};
use crate::permission_level::CodexApprovalPolicy;
use crate::session::errors::CodexError;
use crate::session::helper_roles::search::{SearchCall, SearchCheck};
use crate::tools::{CODEX_PATCH_TOOL, CodexToolAccess};
use crate::transport::connection::read_codex_object;

mod answers;
pub(crate) mod runs;

/// The tool Codex names a shell command by at its hooks.
const CODEX_HOOK_SHELL_TOOL: &str = "Bash";

const PATCH_REFUSAL: &str = "apply_patch is not in this agent's tool list; do not call it again.";
const PATCH_COMMANDS: &[(&str, &str)] = &[
    (CODEX_PATCH_TOOL, PATCH_REFUSAL),
    ("applypatch", PATCH_REFUSAL),
];

/// The headers of a patch's lines that name a file it adds, changes, deletes or moves to.
const PATCH_FILE_HEADERS: [&str; 4] = [
    "*** Add File: ",
    "*** Update File: ",
    "*** Delete File: ",
    "*** Move to: ",
];

/// The prefix of the request id a held call's card is raised under, which no Codex request id has.
const HOOK_REQUEST_ID_PREFIX: &str = "hook:";

/// What the agent reads when its session closed while its call was held.
const SESSION_CLOSED_REASON: &str = "The session closed before anyone answered.";

/// The run a conversation's tool call belongs to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CodexHookCallRun {
    /// The turn keeps its approval policy when a level move changes the next turn.
    pub(crate) approval_policy: CodexApprovalPolicy,
    /// The agent's explicit selection for this run, including an empty selection.
    pub(crate) tools: Option<CodexToolAccess>,
    /// The session.
    pub(crate) session_id: SessionId,
    /// The run.
    pub(crate) run_id: RunId,
}

/// What the checks read about the session and the run a call belongs to.
pub(crate) trait CodexCallRuns: Send + Sync {
    /// The registered run for the caller's session, conversation and turn.
    fn find_call_run(
        &self,
        session_id: SessionId,
        thread_id: &str,
        turn_id: &str,
    ) -> Option<CodexHookCallRun>;

    /// The active conversation's MCP calls, where available.
    fn proxy(
        &self,
        _session_id: SessionId,
        _thread_id: &str,
    ) -> Option<Arc<crate::mcp::proxy::CodexProxy>> {
        None
    }

    /// A session restriction can outlive a helper's generation-specific grants.
    fn helper_search(&self, _session: SessionId) -> Option<SearchCheck> {
        None
    }

    /// The reason `run`'s next call is denied when it reached its token limit or, on a helper, its
    /// turn cap; `None` while it may go on.
    fn read_limit_refusal(&self, run: &CodexHookCallRun) -> Option<String>;
}

/// What the checks read the rules from, raise a held call's card through and read lines with.
pub(crate) struct CodexCallChecksDependencies {
    /// The fixed configuration of an agent working apart from the session's lead.
    pub(crate) agent:
        Option<std::sync::Arc<sidekicks_provider::driver::agent_run::AgentRunSettings>>,
    /// The caller's session tree for native helper messages.
    pub(crate) agent_tree: Arc<PortRegistration<Arc<dyn AgentTreeLookup>>>,
    /// The approval pipeline's intake, where a held call's card is raised.
    pub(crate) permission_asks: Arc<PortRegistration<Arc<dyn PermissionAskPort>>>,
    /// The rules in force on a session, and those revoked.
    pub(crate) session_rules: Arc<PortRegistration<Arc<dyn SessionRulePort>>>,
    /// The daemon-wide bound every command line is read within.
    pub(crate) shell_lines: Arc<ShellLineReadingBound>,
    /// Every provider's background work, which no call's command line may start.
    pub(crate) background_work: Arc<BackgroundWorkForms>,
    /// The shells Codex may start a command's line with, whose `-lc` wrapper a call's line is
    /// read without.
    pub(crate) shells: Arc<crate::shells::CodexShellLookup>,
    /// The run each call belongs to, and its limits.
    pub(crate) runs: Arc<dyn CodexCallRuns>,
    /// The driver's tasks, which its shutdown waits for; a held call's card is taken back on one.
    pub(crate) tasks: TaskTracker,
}

/// A call held for its card.
struct HeldCall {
    target: Arc<answers::HookTarget>,
    answer: oneshot::Sender<CodexHookAnswer>,
}

/// The pre-tool hook's checks, answered ahead of the pauses, and the calls they hold for a card.
pub(crate) struct CodexCallChecks {
    dependencies: CodexCallChecksDependencies,
    /// By request id; never held across an await.
    held_by_request_id: Mutex<HashMap<String, HeldCall>>,
}

/// A held call's card, taken back when the call stops waiting before its answer: the dispatch
/// drops a canceled call's answer, and this hold with it.
struct HeldCallWithdrawal<'checks> {
    checks: &'checks CodexCallChecks,
    asks: Arc<dyn PermissionAskPort>,
    session_id: SessionId,
    request_id: String,
}

/// The members of a hooked call's input the checks read.
#[derive(Deserialize)]
struct HookToolInput {
    command: Option<Value>,
    server: Option<Value>,
}

impl CodexCallChecks {
    /// The checks over `dependencies`.
    pub(crate) fn new(dependencies: CodexCallChecksDependencies) -> Self {
        Self {
            dependencies,
            held_by_request_id: Mutex::new(HashMap::new()),
        }
    }

    /// Refuses the calls a closed session held, whose cards are canceled with its runs.
    pub(crate) fn forget_session(&self, session_id: SessionId) {
        let refused: Vec<HeldCall> = {
            let mut held_calls = self.lock();
            let request_ids: Vec<String> = held_calls
                .iter()
                .filter(|(_, held)| held.target.run.session_id == session_id)
                .map(|(request_id, _)| request_id.clone())
                .collect();
            request_ids
                .iter()
                .filter_map(|request_id| held_calls.remove(request_id))
                .collect()
        };
        for held in refused {
            let _unheard = held.answer.send(CodexHookAnswer::Deny {
                reason: SESSION_CLOSED_REASON.to_owned(),
            });
        }
    }

    // Answers a pre-tool call: a run at its limit, whatever the tool, a refused background
    // command, a held call's answer, or `None` to let the next answerer answer.
    async fn check_call(
        &self,
        input: &CodexHookInput,
    ) -> Result<Option<CodexHookAnswer>, CodexError> {
        let runs = &self.dependencies.runs;
        // A side question runs on a read-only copy with no run. Every other
        // pre-tool call must still have its exact turn after registration.
        let run = if input.owner.is_side_question {
            None
        } else {
            let Some(run) = input.turn_id.as_deref().and_then(|turn_id| {
                runs.find_call_run(input.owner.session_id, &input.thread_id, turn_id)
            }) else {
                return Ok(Some(CodexHookAnswer::Deny {
                    reason: "The hook's conversation is no longer available.".to_owned(),
                }));
            };
            Some(run)
        };
        if let Some(reason) = run.as_ref().and_then(|run| runs.read_limit_refusal(run)) {
            return Ok(Some(CodexHookAnswer::Deny { reason }));
        }
        let tools = self.tools_for(run.as_ref());
        let tool_input = input
            .tool_input
            .as_deref()
            .and_then(|raw| read_codex_object::<HookToolInput>(raw.get()));
        let proxy = run
            .as_ref()
            .and_then(|run| runs.proxy(run.session_id, &input.thread_id));
        let mut server = if let Some(access) = &tools {
            match answers::ServerGrant::resolve(
                access,
                proxy.as_deref(),
                input,
                tool_input.as_ref(),
            ) {
                Ok(grant) => grant,
                Err(answer) => return Ok(Some(answer)),
            }
        } else {
            None
        };
        if let Some(run) = &run
            && let Some(call) = SearchCall::read(input)
            && let Some(check) = runs.helper_search(run.session_id)
        {
            if let Some(reason) = check
                .check(
                    call,
                    input,
                    self.dependencies.agent_tree.port().map(Arc::as_ref),
                    proxy.as_ref(),
                )
                .await?
            {
                return Ok(Some(CodexHookAnswer::Deny {
                    reason: reason.to_owned(),
                }));
            }
            if input
                .turn_id
                .as_deref()
                .and_then(|turn| runs.find_call_run(run.session_id, &input.thread_id, turn))
                .as_ref()
                != Some(run)
                || !runs
                    .helper_search(run.session_id)
                    .is_some_and(|current| check.same_launch(&current))
            {
                return Ok(Some(CodexHookAnswer::Deny {
                    reason: SESSION_CLOSED_REASON.to_owned(),
                }));
            }
        }
        let command = tool_input
            .and_then(|tool_input| tool_input.command)
            .and_then(|command| match command {
                Value::String(command) => Some(command),
                Value::Null
                | Value::Bool(_)
                | Value::Number(_)
                | Value::Array(_)
                | Value::Object(_) => None,
            })
            .filter(|command| !command.is_empty());
        let line_shells = &self.dependencies.shells.snapshot().line_shells;
        let Some(action) = read_hook_action(input, command.as_deref(), line_shells) else {
            return Ok(None);
        };
        if let (ProviderAskAction::Command { .. }, Some(line)) = (&action, command)
            && let Some(reason) = self.refuse_shell_command(line, tools.as_ref()).await
        {
            return Ok(Some(CodexHookAnswer::Deny { reason }));
        }
        let (Some(run), Some(turn)) = (run, input.turn_id.as_deref()) else {
            return Ok(None);
        };
        let mut mcp_tool = if let ProviderAskAction::Tool { tool_name } = &action {
            proxy
                .as_ref()
                .and_then(|proxy| proxy.hooked_tool(input.tool_use_id.as_deref(), turn, tool_name))
        } else {
            None
        };
        let ports = self
            .dependencies
            .permission_asks
            .port()
            .zip(self.dependencies.session_rules.port());
        let check = match ports {
            Some((_, rules)) => {
                self.check_call_rules(rules.as_ref(), run.session_id, &action, mcp_tool.as_ref())
                    .await?
            }
            None => SessionRuleCheck::Continue,
        };
        let recheck = match check {
            SessionRuleCheck::Continue => false,
            SessionRuleCheck::Prompt => true,
            SessionRuleCheck::Recorded { tool, is_active } => {
                if mcp_tool.is_none()
                    && let ProviderAskAction::Tool { tool_name } = &action
                    && let Some(proxy) = &proxy
                {
                    mcp_tool = proxy.recorded_tool(tool_name, &tool);
                }
                !is_active || !mcp_tool.as_ref().is_some_and(McpToolAsk::is_resolved)
            }
        };
        if let Some(grant) = &mut server
            && let Err(answer) = grant.check(runs.as_ref(), &run, &input.thread_id, turn)
        {
            return Ok(Some(answer));
        }
        let Some((asks, _)) = ports else {
            return Ok(None);
        };
        match mcp_tool.as_ref().map(McpToolAsk::decision) {
            Some(McpToolDecision::Disabled) => {
                return Ok(Some(CodexHookAnswer::Deny {
                    reason: DISABLED_TOOL_REFUSAL.to_owned(),
                }));
            }
            // A separate explicit approval still goes through Codex's native checks.
            Some(McpToolDecision::Allow) => return Ok(None),
            Some(McpToolDecision::Ask | McpToolDecision::Provider) | None => {}
        }
        if !recheck {
            return Ok(None);
        }
        if run.approval_policy == CodexApprovalPolicy::Never {
            return Ok(Some(CodexHookAnswer::Deny {
                reason: ASKING_TOOL_REFUSAL.to_owned(),
            }));
        }
        self.hold_call(Arc::clone(asks), input, run, action, mcp_tool, server)
            .await
    }

    fn tools_for(&self, run: Option<&CodexHookCallRun>) -> Option<CodexToolAccess> {
        match run {
            Some(run) => run.tools.clone(),
            None => self
                .dependencies
                .agent
                .as_deref()
                .and_then(|agent| agent.agent_settings.as_ref())
                .and_then(CodexToolAccess::for_agent),
        }
    }

    // The line is read once, on the bound's blocking thread, its `-c` and `eval` strings with it.
    async fn refuse_shell_command(
        &self,
        line: String,
        tools: Option<&CodexToolAccess>,
    ) -> Option<String> {
        let background_work = Arc::clone(&self.dependencies.background_work);
        let denied = if tools.is_some_and(|tools| tools.denies(CODEX_PATCH_TOOL)) {
            PATCH_COMMANDS
        } else {
            &[]
        };
        self.dependencies
            .shell_lines
            .read(line.len(), move |reader| {
                let reading = reader.read(&line);
                refuse_shell_command(&background_work, denied, reader, &reading)
            })
            .await
            .expect("a shell-line read never panics, and a panic ends the daemon")
            .map(str::to_owned)
    }

    // Each file of a change is looked up on its own, since a rule names one file.
    async fn check_call_rules(
        &self,
        rules: &dyn SessionRulePort,
        session_id: SessionId,
        action: &ProviderAskAction,
        mcp_tool: Option<&McpToolAsk>,
    ) -> Result<SessionRuleCheck, CodexError> {
        let subjects = match action {
            ProviderAskAction::FileChange { paths } => paths
                .iter()
                .map(|path| ProviderAskAction::FileChange {
                    paths: vec![path.clone()],
                })
                .collect(),
            ProviderAskAction::Command { .. }
            | ProviderAskAction::CommandInput { .. }
            | ProviderAskAction::FileRead { .. }
            | ProviderAskAction::Search { .. }
            | ProviderAskAction::Network { .. }
            | ProviderAskAction::Tool { .. } => vec![action.clone()],
        };
        for subject in subjects {
            let check = rules
                .check_rule(session_id, subject, mcp_tool.cloned())
                .await
                .map_err(|cause| CodexError::PortFailed {
                    port: "session rule",
                    cause,
                })?;
            if !matches!(check, SessionRuleCheck::Continue) {
                return Ok(check);
            }
        }
        Ok(SessionRuleCheck::Continue)
    }

    // Holds the call until its card is answered. A call that stops waiting first takes its card
    // back, through the withdrawal its dropped hold makes.
    async fn hold_call(
        &self,
        asks: Arc<dyn PermissionAskPort>,
        input: &CodexHookInput,
        run: CodexHookCallRun,
        action: ProviderAskAction,
        mcp_tool: Option<McpToolAsk>,
        server: Option<answers::ServerGrant>,
    ) -> Result<Option<CodexHookAnswer>, CodexError> {
        // A repeated native call id must never replace the hook awaiting an earlier answer.
        let request_id = format!("{HOOK_REQUEST_ID_PREFIX}{}", mint_uuid_v7());
        let tool_input = input
            .tool_input
            .as_deref()
            .and_then(|raw| serde_json::from_str::<Value>(raw.get()).ok())
            .unwrap_or(Value::Null);
        let (answer, answered) = oneshot::channel();
        self.lock().insert(
            request_id.clone(),
            HeldCall {
                target: Arc::new(answers::HookTarget::new(
                    input,
                    run.clone(),
                    &action,
                    &tool_input,
                    server,
                )),
                answer,
            },
        );
        let hold = HeldCallWithdrawal {
            checks: self,
            asks: Arc::clone(&asks),
            session_id: run.session_id,
            request_id: request_id.clone(),
        };
        // A revoked spelling alone can require a card, but cannot identify a new rule.
        let rule_scopes = if matches!(action, ProviderAskAction::Tool { .. })
            && !mcp_tool.as_ref().is_some_and(McpToolAsk::can_remember)
        {
            Vec::new()
        } else {
            vec![RememberedScopeKind::Session]
        };
        let taken = asks
            .take_ask(ProviderPermissionAsk {
                agent_notes: None,
                mcp_tool,
                session_id: run.session_id,
                run_id: run.run_id,
                request_id: request_id.clone(),
                tool_name: input
                    .tool_name
                    .clone()
                    .unwrap_or_else(|| CODEX_HOOK_SHELL_TOOL.to_owned()),
                input: tool_input,
                action,
                rule_scopes,
                command_rule: None,
                is_provider_flagged: false,
                is_asked_by_rule: false,
                tool_call_id: input.tool_use_id.clone(),
                prompt: None,
                edit_follow_up: None,
                correction_of: None,
            })
            .await;
        if let Err(cause) = taken {
            // No card was raised, so none is withdrawn.
            self.lock().remove(&request_id);
            return Err(CodexError::PortFailed {
                port: "permission ask",
                cause,
            });
        }
        let answer = answered.await.unwrap_or_else(|_| CodexHookAnswer::Deny {
            reason: SESSION_CLOSED_REASON.to_owned(),
        });
        drop(hold);
        Ok(Some(answer))
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, HeldCall>> {
        lock(&self.held_by_request_id)
    }
}

impl CodexHookAnswerer for CodexCallChecks {
    /// A pre-tool call is refused, denied at its run's limit, held, or let through to the next
    /// answerer; a post-tool call always goes on. Fails when the rules could not be read or the
    /// card could not be raised.
    fn answer<'a>(
        &'a self,
        input: &'a CodexHookInput,
        _token: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<Option<CodexHookAnswer>, CodexError>> {
        match input.event {
            CodexHookEvent::PreToolUse => self.check_call(input).boxed(),
            CodexHookEvent::PostToolUse => async { Ok(None) }.boxed(),
        }
    }
}

impl Drop for HeldCallWithdrawal<'_> {
    fn drop(&mut self) {
        // An answered or forgotten call left the map already, and its card is settled.
        if self.checks.lock().remove(&self.request_id).is_none() {
            return;
        }
        let asks = Arc::clone(&self.asks);
        let withdrawal = ProviderPermissionAskWithdrawal {
            session_id: self.session_id,
            request_id: std::mem::take(&mut self.request_id),
        };
        self.checks.dependencies.tasks.spawn(async move {
            if let Err(error) = asks.withdraw_ask(withdrawal).await {
                tracing::warn!(
                    error = &*error as &(dyn std::error::Error + 'static),
                    "the card of a Codex hook call that stopped waiting could not be withdrawn"
                );
            }
        });
    }
}

// What a hooked call would do: a command as the line its shell runs, past the `-lc` wrapper of
// any of `line_shells` or a system shell, a patch's files resolved against the call's folder, or a
// tool by its delivered name. Codex can omit a server prefix.
fn read_hook_action(
    input: &CodexHookInput,
    command: Option<&str>,
    line_shells: &[PathBuf],
) -> Option<ProviderAskAction> {
    let tool_name = input.tool_name.as_deref()?;
    if tool_name == CODEX_HOOK_SHELL_TOOL {
        return command.map(|command| ProviderAskAction::Command {
            syntax: CommandSyntax::Shell,
            command: unwrap_shell_command_line(command, line_shells).into_owned(),
        });
    }
    if tool_name == CODEX_PATCH_TOOL {
        let base = input.cwd.as_deref().unwrap_or("/");
        let paths: Vec<String> = command
            .unwrap_or_default()
            .lines()
            .filter_map(patch_file_name)
            .filter(|named| !named.is_empty())
            // A name that cannot be resolved keeps its own words, so its subject is still looked
            // up rather than the change let through.
            .map(|named| resolve_path_against(base, named).unwrap_or_else(|_| named.to_owned()))
            .collect();
        return (!paths.is_empty()).then_some(ProviderAskAction::FileChange { paths });
    }
    Some(ProviderAskAction::Tool {
        tool_name: tool_name.to_owned(),
    })
}

fn patch_file_name(line: &str) -> Option<&str> {
    let line = line.trim();
    PATCH_FILE_HEADERS
        .iter()
        .find_map(|header| line.strip_prefix(header))
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::sync::Arc;

    use futures::FutureExt;
    use futures::future::BoxFuture;
    use serde_json::{Map, Value, json};
    use sidekicks_contracts::run::id::RunId;
    use sidekicks_contracts::session::id::SessionId;
    use sidekicks_contracts::wire::id::mint_uuid_v7;
    use sidekicks_policy::ask_rule::ProviderAskRule;
    use sidekicks_policy::shell_commands::reading_bound::ShellLineReadingBound;
    use sidekicks_provider::background_work::BackgroundWorkForms;
    use sidekicks_provider::driver::run_control::HelperStopReason;
    use sidekicks_provider::port::permission_ask::test_port::RecordedAsks;
    use sidekicks_provider::port::permission_ask::{
        PermissionAskPort, ProviderAskAction, ProviderPermissionAnswer,
        ProviderPermissionAskWithdrawal,
    };
    use sidekicks_provider::port::session_rules::{SessionRuleCheck, SessionRulePort};
    use sidekicks_std::port_registration::PortRegistration;
    use tokio_util::sync::CancellationToken;
    use tokio_util::task::TaskTracker;

    use super::{CodexCallChecks, CodexCallChecksDependencies, CodexCallRuns, CodexHookCallRun};
    use crate::DESCRIPTOR;
    use crate::hooks::server::{
        CodexHookAnswer, CodexHookCall, CodexHookDispatch, CodexHookEvent, CodexHookOwner,
    };
    use crate::lifecycle::compose_hook_answerers;
    use crate::run::stopped_helpers::CodexStoppedHelpers;

    type PortFailure = Box<dyn Error + Send + Sync>;

    /// Every call belongs to one live run, at its token limit or below it.
    struct OneRun {
        run: CodexHookCallRun,
        is_at_limit: bool,
    }

    impl CodexCallRuns for OneRun {
        fn find_call_run(
            &self,
            session_id: SessionId,
            _thread_id: &str,
            _turn_id: &str,
        ) -> Option<CodexHookCallRun> {
            (self.run.session_id == session_id).then(|| self.run.clone())
        }

        fn read_limit_refusal(&self, run: &CodexHookCallRun) -> Option<String> {
            (self.is_at_limit && *run == self.run).then(|| HelperStopReason::TokenLimit.sentence())
        }
    }

    // One run of the test session, at its token limit or below it.
    fn one_run(is_at_limit: bool) -> OneRun {
        OneRun {
            run: CodexHookCallRun {
                approval_policy: crate::permission_level::CodexApprovalPolicy::OnRequest,
                tools: None,
                session_id: sidekicks_provider::driver::test_registry::fixed_session_id(),
                run_id: RunId::try_from(mint_uuid_v7()).expect("a minted UUID is a run id"),
            },
            is_at_limit,
        }
    }

    // The checks over `runs` with `git push` revoked, the asks they raise cards through, and the
    // dispatch point the driver composes over them.
    fn composed_checks(
        runs: OneRun,
    ) -> (
        Arc<CodexCallChecks>,
        Arc<RecordedAsks>,
        Arc<CodexHookDispatch>,
    ) {
        let asks = Arc::new(RecordedAsks::default());
        let permission_asks = Arc::new(PortRegistration::new("permission ask"));
        let ask_port: Arc<dyn PermissionAskPort> = asks.clone();
        assert!(permission_asks.register(ask_port).is_ok());
        let session_rules = Arc::new(PortRegistration::new("session rule"));
        let rule_port: Arc<dyn SessionRulePort> = Arc::new(RevokedPush);
        assert!(session_rules.register(rule_port).is_ok());
        let checks = Arc::new(CodexCallChecks::new(CodexCallChecksDependencies {
            agent_tree: Arc::new(PortRegistration::new("agent tree lookup")),
            agent: None,
            permission_asks,
            session_rules,
            shell_lines: Arc::new(ShellLineReadingBound::new(4096)),
            background_work: Arc::new(BackgroundWorkForms::of_providers(&[&DESCRIPTOR])),
            shells: Arc::new(crate::shells::CodexShellLookup::new(
                sidekicks_platforms::LoginEnvironment::fixed([]),
            )),
            runs: Arc::new(runs),
            tasks: TaskTracker::new(),
        }));
        let stopped_helpers = Arc::new(CodexStoppedHelpers::new(TaskTracker::new()));
        let (pauses, _) = crate::hooks::pause::tests::pauses_over(Arc::new(PortRegistration::new(
            "agent tree lookup",
        )));
        let dispatch = Arc::new(CodexHookDispatch::new(compose_hook_answerers(
            &stopped_helpers,
            &pauses,
            &checks,
        )));
        (checks, asks, dispatch)
    }

    /// Holds `git push` revoked and nothing else.
    struct RevokedPush;

    impl SessionRulePort for RevokedPush {
        fn read_session_rules(
            &self,
            _session_id: SessionId,
        ) -> BoxFuture<'_, Result<Vec<ProviderAskRule>, PortFailure>> {
            async { Ok(Vec::new()) }.boxed()
        }

        fn check_rule(
            &self,
            _session_id: SessionId,
            action: ProviderAskAction,
            _mcp_tool: Option<sidekicks_provider::port::permission_ask::McpToolAsk>,
        ) -> BoxFuture<'_, Result<SessionRuleCheck, PortFailure>> {
            // Any subject whose words start `git push`, so a line read leniently would match too.
            let is_push = if let ProviderAskAction::Command { command, .. } = &action {
                command.split_whitespace().take(2).eq(["git", "push"])
            } else {
                false
            };
            async move {
                Ok(if is_push {
                    SessionRuleCheck::Prompt
                } else {
                    SessionRuleCheck::Continue
                })
            }
            .boxed()
        }
    }

    // A pre-tool call of the shell tool running `command`, Codex's id for it `call_id`.
    fn bash_call(call_id: &str, command: &str) -> CodexHookCall {
        tool_call("Bash", call_id, command)
    }

    // A pre-tool call of `tool_name` whose input names `command`.
    fn tool_call(tool_name: &str, call_id: &str, command: &str) -> CodexHookCall {
        let Value::Object(arguments) = json!({
            "hook_event_name": "PreToolUse",
            "turn_id": "turn-1",
            "tool_name": tool_name,
            "tool_use_id": call_id,
            "tool_input": { "command": command },
            "cwd": "/work",
        }) else {
            panic!("the arguments are an object");
        };
        CodexHookCall {
            owner: CodexHookOwner {
                session_id: sidekicks_provider::driver::test_registry::fixed_session_id(),
                is_side_question: false,
            },
            arguments,
            meta: Map::from_iter([("threadId".to_owned(), json!("thread-1"))]),
        }
    }

    fn shell_call(call_id: &str) -> CodexHookCall {
        bash_call(call_id, "/bin/zsh -lc 'git push'")
    }

    // Killed by the checks left out of the driver's answerers, by a run's limit never read (its
    // call passing), by the limit read only for a call the gate asks about (the web search, which
    // asks for nothing, passing), and by every run denied (the call under its limit denied).
    #[tokio::test]
    async fn a_call_of_a_run_at_its_token_limit_is_denied_and_one_under_it_goes_on() {
        let (_checks, _asks, at_limit) = composed_checks(one_run(true));
        let (_checks, _asks, under_limit) = composed_checks(one_run(false));
        let token = CancellationToken::new();

        let denied = at_limit
            .answer(
                CodexHookEvent::PreToolUse,
                tool_call("web_search", "call-1", "rust"),
                &token,
            )
            .await;
        let gone_on = under_limit
            .answer(
                CodexHookEvent::PreToolUse,
                bash_call("call-2", "ls"),
                &token,
            )
            .await;

        assert_eq!(
            denied,
            Some(CodexHookAnswer::Deny {
                reason: HelperStopReason::TokenLimit.sentence(),
            })
        );
        assert_eq!(gone_on, Some(CodexHookAnswer::Pass));
    }

    // A line not read whole keeps today's handling: the unterminated quote leaves `git push`
    // unread as the revoked subject, so the call goes on, neither refused nor held for a card.
    // Killed by an unread line refused or held.
    #[tokio::test]
    async fn a_shell_line_with_an_unterminated_quote_is_never_refused() {
        let (_checks, asks, dispatch) = composed_checks(one_run(false));

        let answer = dispatch
            .answer(
                CodexHookEvent::PreToolUse,
                bash_call("call-1", r#"git push "unterminated"#),
                &CancellationToken::new(),
            )
            .await;

        assert_eq!(answer, Some(CodexHookAnswer::Pass));
        assert!(asks.taken().is_empty(), "no card is raised for the line");
    }

    // Killed by answering a revoked subject's call without holding it, by settling it without the
    // card's answer, and by a canceled call leaving its card raised.
    #[tokio::test(start_paused = true)]
    async fn a_call_on_a_revoked_subject_is_held_until_its_card_is_answered() {
        let runs = one_run(false);
        let CodexHookCallRun {
            session_id, run_id, ..
        } = runs.run;
        let (checks, asks, dispatch) = composed_checks(runs);
        let answer = |call_id: &'static str, token: CancellationToken| {
            let dispatch = Arc::clone(&dispatch);
            tokio::spawn(async move {
                dispatch
                    .answer(CodexHookEvent::PreToolUse, shell_call(call_id), &token)
                    .await
            })
        };

        let held = answer("call-1", CancellationToken::new());
        asks.changed().await;
        let card = asks.taken()[0].clone();
        assert_eq!(card.tool_call_id.as_deref(), Some("call-1"));
        assert_eq!(card.run_id, run_id);
        tokio::task::yield_now().await;
        assert!(!held.is_finished(), "the call waits for its card's answer");

        let allow = ProviderPermissionAnswer::Allow {
            correction: None,
            made_rule: None,
            answered_by_rule: None,
            agent_notes: None,
        };
        assert!(
            checks
                .settle(run_id, &card.request_id, &allow)
                .await
                .expect("the held hook takes the answer")
        );
        assert_eq!(
            held.await.expect("the call's task ends"),
            Some(CodexHookAnswer::Pass)
        );

        let token = CancellationToken::new();
        let abandoned = answer("call-2", token.clone());
        asks.changed().await;
        let request_id = asks.taken()[1].request_id.clone();
        token.cancel();
        assert_eq!(abandoned.await.expect("the call's task ends"), None);
        asks.changed().await;
        assert_eq!(
            asks.withdrawn(),
            vec![ProviderPermissionAskWithdrawal {
                session_id,
                request_id: request_id.clone(),
            }]
        );
        assert!(
            !checks
                .settle(run_id, &request_id, &allow)
                .await
                .expect("the call has already withdrawn")
        );
    }
}
