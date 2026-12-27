//! The helper a Codex collaboration call aims at, by the call's `target` or `id`, resolved as Codex
//! resolves it: a target that reads as a thread id names that thread; `/root` names the lead; a
//! path from `/` names the node there; any other reference names the node at the caller's path
//! joined with it, the lead's path being `/root`. A spawn or a wait names no helper. A call aimed
//! at a helper a pause holds, the person's or an interrupt's, is checked when it can proceed.
use std::error::Error;

use serde_json::Value;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::hook_pauses::{HELD_TARGET_REASON, PausedRole};
use sidekicks_provider::driver::native_helpers::side_question_denial;
use sidekicks_provider::driver::session_messages::target_unread_reason;
use sidekicks_provider::port::agent_tree_lookup::{AgentTreeHelper, AgentTreeLookup};
use sidekicks_std::error_description::describe_error;
use uuid::Uuid;

use super::CodexRunPauses;
use crate::DESCRIPTOR;
use crate::hooks::server::{CodexHookAnswer, CodexHookInput};
use crate::service::supervisor::CodexService;
use crate::transport::connection::read_codex_object;

/// The tool Codex names a message to another agent by at its hooks.
pub(crate) const CODEX_SEND_MESSAGE_TOOL: &str = "send_message";

/// The tool Codex names a follow-up task for another agent by at its hooks.
pub(crate) const CODEX_FOLLOWUP_TASK_TOOL: &str = "followup_task";

/// The tool Codex names an interrupt of another agent by at its hooks.
const CODEX_INTERRUPT_AGENT_TOOL: &str = "interrupt_agent";

/// V1's namespaced follow-up, flattened for the hook.
pub(crate) const CODEX_SEND_INPUT_TOOL: &str = "multi_agent_v1send_input";

/// Only V1's resume takes an `id`. The other calls take a `target`.
pub(crate) const CODEX_RESUME_AGENT_TOOL: &str = "multi_agent_v1resume_agent";

/// Codex matches Agent as an alias, but serializes this spelling for both versions.
pub(crate) const CODEX_SPAWN_TOOL: &str = "spawn_agent";

/// Collaboration calls a read-only copy checks before starting or addressing a helper.
pub(crate) const COPY_TOOLS: [&str; 8] = [
    CODEX_SPAWN_TOOL,
    CODEX_SEND_MESSAGE_TOOL,
    CODEX_FOLLOWUP_TASK_TOOL,
    CODEX_INTERRUPT_AGENT_TOOL,
    "stop_agent",
    CODEX_SEND_INPUT_TOOL,
    CODEX_RESUME_AGENT_TOOL,
    "multi_agent_v1close_agent",
];

/// The path Codex gives the session's lead.
const ROOT_PATH: &str = "/root";

// What a collaboration call's target names, before any read.
enum AimedTarget {
    Thread(String),
    Path(PathReference),
}

// A target read as a path in the session's agent tree.
enum PathReference {
    Absolute(String),
    Relative(String),
}

impl CodexRunPauses {
    /// Denies a collaboration call aimed at a helper a pause holds with [`HELD_TARGET_REASON`],
    /// and one whose target could not be read with the read's cause; `None` for any other call.
    /// A side question must also check the most recent run of a resting helper.
    pub(super) async fn answer_aimed_call(
        &self,
        input: &CodexHookInput,
    ) -> Option<CodexHookAnswer> {
        let target = aimed_target(input)?;
        let session_id = input.owner.session_id;
        let is_copy = input.owner.is_side_question;
        if let AimedTarget::Thread(thread_id) = &target
            && (!is_copy || self.is_helper_held(session_id, thread_id))
        {
            return self.held_denial(session_id, thread_id);
        }
        if !is_copy && !self.holds_helper_of(session_id) {
            return None;
        }
        let Some(lookup) = self.agent_tree.port() else {
            return Some(CodexHookAnswer::Deny {
                reason: target_unread_reason("the agent list is unavailable"),
            });
        };
        let found = target.resolve(lookup.as_ref(), input).await;
        match found {
            Ok(Some(helper)) => {
                if is_copy && let Some(reason) = side_question_denial(&helper) {
                    return Some(CodexHookAnswer::Deny { reason });
                }
                self.held_denial(session_id, &helper.subagent_id)
            }
            Ok(None) => None,
            Err(error) => Some(CodexHookAnswer::Deny {
                reason: target_unread_reason(&describe_error(&*error)),
            }),
        }
    }

    fn held_denial(&self, session_id: SessionId, thread_id: &str) -> Option<CodexHookAnswer> {
        self.is_helper_held(session_id, thread_id)
            .then(|| CodexHookAnswer::Deny {
                reason: HELD_TARGET_REASON.to_owned(),
            })
    }

    // Whether a pause holds the helper conversation `thread_id`; a pause outliving its run, which
    // the helper's retirement lets go, holds nothing.
    fn is_helper_held(&self, session_id: SessionId, thread_id: &str) -> bool {
        let owner = (session_id, thread_id.to_owned());
        self.lock().pauses.get(&owner).is_some_and(|pause| {
            pause.role() == PausedRole::Helper
                && self
                    .run_control
                    .owns_run(&owner, pause.detail().run_id, None)
        })
    }

    // Whether a pause holds any helper of `session_id`.
    fn holds_helper_of(&self, session_id: SessionId) -> bool {
        self.lock()
            .pauses
            .find(|pause| pause.role() == PausedRole::Helper && *pause.session_id() == session_id)
            .is_some()
    }
}

// The target a call of one of the aimed tools names; `None` for any other tool, a target missing
// or empty, which Codex refuses itself, and the lead's path.
fn aimed_target(input: &CodexHookInput) -> Option<AimedTarget> {
    let tool_name = input.tool_name.as_deref()?;
    if tool_name == CODEX_SPAWN_TOOL || !COPY_TOOLS.contains(&tool_name) {
        return None;
    }
    let call = read_codex_object::<Value>(input.tool_input.as_deref()?.get())?;
    let target = target_name(input, &call)?;
    Some(AimedTarget::parse(target.to_owned()))
}

/// Read only the identity field the selected native tool actually consumes.
pub(crate) fn target_name<'a>(input: &CodexHookInput, call: &'a Value) -> Option<&'a str> {
    let field = if input.tool_name.as_deref()? == CODEX_RESUME_AGENT_TOOL {
        "id"
    } else {
        "target"
    };
    call[field]
        .as_str()
        .filter(|target| !target.is_empty() && *target != ROOT_PATH)
}

/// A copy can address one of its own active helpers directly, by path or
/// relative to the copy's root. These tasks have no durable agent-tree rows.
pub(crate) fn copy_target_matches(target: &str) -> impl Fn(&str, Option<&str>) -> bool {
    let (target, by_id) = match AimedTarget::parse(target.to_owned()) {
        AimedTarget::Thread(id) => (id, true),
        AimedTarget::Path(PathReference::Absolute(path)) => (path, false),
        AimedTarget::Path(PathReference::Relative(id)) => (format!("{ROOT_PATH}/{id}"), false),
    };
    move |thread, path| {
        if by_id {
            target == thread
        } else {
            path == Some(target.as_str())
        }
    }
}

impl AimedTarget {
    fn parse(target: String) -> Self {
        if let Ok(thread) = Uuid::parse_str(&target) {
            return Self::Thread(thread.to_string());
        }
        Self::Path(if target.starts_with('/') {
            PathReference::Absolute(target)
        } else {
            PathReference::Relative(target)
        })
    }

    async fn resolve(
        self,
        lookup: &dyn AgentTreeLookup,
        input: &CodexHookInput,
    ) -> Result<Option<AgentTreeHelper>, Box<dyn Error + Send + Sync>> {
        let session_id = input.owner.session_id;
        match self {
            Self::Thread(thread_id) => {
                lookup
                    .helper_by_subagent_id(session_id, DESCRIPTOR.provider_id(), thread_id)
                    .await
            }
            Self::Path(reference) => find_target_helper(lookup, session_id, input, reference).await,
        }
    }
}

/// The session's own helper named by a native message or resume call.
/// Fails if the caller's path or the target cannot be read.
pub(crate) async fn helper_target(
    service: &CodexService,
    lookup: Option<&dyn AgentTreeLookup>,
    input: &CodexHookInput,
    target: String,
) -> Result<Option<String>, Box<dyn Error + Send + Sync>> {
    let target = AimedTarget::parse(target);
    if let AimedTarget::Thread(id) = &target
        && service
            .session_of_thread(id)
            .or_else(|| service.former_session_of_thread(id))
            == Some(input.owner.session_id)
    {
        return Ok(Some(id.clone()));
    }
    let Some(lookup) = lookup else {
        return Ok(None);
    };
    Ok(target
        .resolve(lookup, input)
        .await?
        .map(|helper| helper.subagent_id))
}

// The thread of the helper `reference` names in `session_id`, `None` where no node holds its
// path or the caller of a relative reference has no known path. Fails when a read fails.
async fn find_target_helper(
    lookup: &dyn AgentTreeLookup,
    session_id: SessionId,
    input: &CodexHookInput,
    reference: PathReference,
) -> Result<Option<AgentTreeHelper>, Box<dyn Error + Send + Sync>> {
    let path = match reference {
        PathReference::Absolute(path) => path,
        PathReference::Relative(reference) => {
            let caller_path = if input.root_thread_id.as_deref() == Some(input.thread_id.as_str()) {
                ROOT_PATH.to_owned()
            } else {
                let caller = lookup
                    .helper_by_subagent_id(
                        session_id,
                        DESCRIPTOR.provider_id(),
                        input.thread_id.clone(),
                    )
                    .await?;
                let Some(caller_path) = caller.and_then(|caller| caller.provider_path) else {
                    return Ok(None);
                };
                caller_path
            };
            format!("{caller_path}/{reference}")
        }
    };
    lookup.helper_by_provider_path(session_id, path).await
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::sync::Arc;

    use futures::FutureExt;
    use futures::future::BoxFuture;
    use rstest::rstest;
    use serde_json::json;
    use serde_json::value::RawValue;
    use sidekicks_contracts::agent::tree::ChildHandle;
    use sidekicks_contracts::provider::id::ProviderId;
    use sidekicks_contracts::run::id::RunId;
    use sidekicks_contracts::run::state::RunState;
    use sidekicks_contracts::session::id::SessionId;
    use sidekicks_provider::driver::hook_pauses::{HELD_TARGET_REASON, PausedRole};
    use sidekicks_provider::driver::test_registry::fixed_session_id;
    use sidekicks_provider::port::agent_tree_lookup::{
        AgentTreeHelper, AgentTreeLookup, HelperRecipient, RestingHelper,
    };
    use sidekicks_std::port_registration::PortRegistration;
    use tokio_util::sync::CancellationToken;

    use super::{CODEX_FOLLOWUP_TASK_TOOL, CODEX_INTERRUPT_AGENT_TOOL, CODEX_SEND_MESSAGE_TOOL};
    use crate::hooks::pause::tests::{pause, pauses_over};
    use crate::hooks::server::{
        CodexHookAnswer, CodexHookAnswerer, CodexHookEvent, CodexHookInput, CodexHookOwner,
    };

    const LEAD: &str = "0190a5d2-7c1e-7d3a-9b2f-4c8e6a1f3b00";
    const CALLER: &str = "0190a5d2-7c1e-7d3a-9b2f-4c8e6a1f3b01";
    const HELD_CHILD: &str = "0190a5d2-7c1e-7d3a-9b2f-4c8e6a1f3b02";
    const RUNNING_CHILD: &str = "0190a5d2-7c1e-7d3a-9b2f-4c8e6a1f3b03";

    /// The session's agent tree: the helper caller at `/root/caller`, under it the held child at
    /// `/root/caller/worker` and the running one at `/root/caller/other`.
    struct Tree;

    type Lookup<'a> = BoxFuture<'a, Result<Option<AgentTreeHelper>, Box<dyn Error + Send + Sync>>>;

    const NODES: [(&str, &str); 3] = [
        (CALLER, "/root/caller"),
        (HELD_CHILD, "/root/caller/worker"),
        (RUNNING_CHILD, "/root/caller/other"),
    ];

    fn node(found: Option<&(&str, &str)>) -> Option<AgentTreeHelper> {
        found.map(|(thread_id, path)| AgentTreeHelper {
            child_handle: ChildHandle::new(format!("child-{thread_id}")).expect("a handle"),
            subagent_id: (*thread_id).to_owned(),
            provider_path: Some((*path).to_owned()),
            own_run_id: RunId::new("0190a5d2-7c1e-7d3a-9b2f-4c8e6a1f3b5e").expect("a run id"),
            own_run_state: RunState::Running,
            own_run_stop_trigger: None,
        })
    }

    impl AgentTreeLookup for Tree {
        fn resting_helper(
            &self,
            _recipient: HelperRecipient,
        ) -> BoxFuture<'_, Result<Option<RestingHelper>, Box<dyn Error + Send + Sync>>> {
            async { Ok(None) }.boxed()
        }

        fn helper_by_subagent_id(
            &self,
            _session_id: SessionId,
            _provider_name: ProviderId,
            subagent_id: String,
        ) -> Lookup<'_> {
            let found = node(
                NODES
                    .iter()
                    .find(|(thread_id, _)| *thread_id == subagent_id),
            );
            async move { Ok(found) }.boxed()
        }

        fn helper_by_name(&self, _session_id: SessionId, _name: String) -> Lookup<'_> {
            async { Ok(None) }.boxed()
        }

        fn helper_by_provider_path(&self, _session_id: SessionId, path: String) -> Lookup<'_> {
            let found = node(NODES.iter().find(|(_, node_path)| *node_path == path));
            async move { Ok(found) }.boxed()
        }
    }

    // One pre-tool call of `tool_name` by the helper caller, its input naming `target`.
    fn aimed_call(tool_name: &str, target: &str) -> CodexHookInput {
        CodexHookInput {
            owner: CodexHookOwner {
                session_id: fixed_session_id(),
                is_side_question: false,
            },
            event: CodexHookEvent::PreToolUse,
            thread_id: CALLER.to_owned(),
            root_thread_id: Some(LEAD.to_owned()),
            turn_id: Some("turn-1".to_owned()),
            tool_name: Some(tool_name.to_owned()),
            tool_use_id: Some("call-1".to_owned()),
            tool_input: Some(
                RawValue::from_string(json!({ "target": target, "message": "go on" }).to_string())
                    .expect("a JSON input"),
            ),
            tool_response: None,
            cwd: None,
        }
    }

    // Killed by the check removed (a held child's call passing), by every child denied (the
    // running child's call or a spawn or wait denied), and by a relative path read against the
    // lead's path (`worker` resolved to `/root/worker`, which no node holds). A paused child and
    // an interrupted one are the same pause on Codex, so one held child serves both.
    #[rstest]
    #[case::send_by_thread(CODEX_SEND_MESSAGE_TOOL, HELD_CHILD, true)]
    #[case::send_by_absolute_path(CODEX_SEND_MESSAGE_TOOL, "/root/caller/worker", true)]
    #[case::send_by_relative_path(CODEX_SEND_MESSAGE_TOOL, "worker", true)]
    #[case::followup_by_thread(CODEX_FOLLOWUP_TASK_TOOL, HELD_CHILD, true)]
    #[case::followup_by_absolute_path(CODEX_FOLLOWUP_TASK_TOOL, "/root/caller/worker", true)]
    #[case::followup_by_relative_path(CODEX_FOLLOWUP_TASK_TOOL, "worker", true)]
    #[case::interrupt_by_thread(CODEX_INTERRUPT_AGENT_TOOL, HELD_CHILD, true)]
    #[case::interrupt_by_absolute_path(CODEX_INTERRUPT_AGENT_TOOL, "/root/caller/worker", true)]
    #[case::interrupt_by_relative_path(CODEX_INTERRUPT_AGENT_TOOL, "worker", true)]
    #[case::send_to_a_running_child_by_thread(CODEX_SEND_MESSAGE_TOOL, RUNNING_CHILD, false)]
    #[case::send_to_a_running_child_by_path(CODEX_SEND_MESSAGE_TOOL, "other", false)]
    #[case::interrupt_of_a_running_child(CODEX_INTERRUPT_AGENT_TOOL, "/root/caller/other", false)]
    #[case::spawn("spawn_agent", "worker", false)]
    #[case::wait("wait_agent", HELD_CHILD, false)]
    #[tokio::test(start_paused = true)]
    async fn a_collaboration_call_aimed_at_a_held_child_is_denied(
        #[case] tool_name: &str,
        #[case] target: &str,
        #[case] is_denied: bool,
    ) {
        let agent_tree: Arc<PortRegistration<Arc<dyn AgentTreeLookup>>> =
            Arc::new(PortRegistration::new("agent tree lookup"));
        agent_tree
            .register(Arc::new(Tree))
            .expect("the first registration");
        let (pauses, _run_control) = pauses_over(agent_tree);
        pauses
            .pause(HELD_CHILD, PausedRole::Helper, pause(), false)
            .expect("live helper");

        let answer = pauses
            .answer(&aimed_call(tool_name, target), &CancellationToken::new())
            .await
            .expect("the pauses never fail");

        let expected = is_denied.then(|| CodexHookAnswer::Deny {
            reason: HELD_TARGET_REASON.to_owned(),
        });
        assert_eq!(answer, expected);
    }

    // A side question's copy, its own root and no node of the tree, messaging a paused helper by
    // its path gets the answer the session's own call gets. Killed by the call's session read
    // from its run (the copy has none, so its message passes).
    #[tokio::test(start_paused = true)]
    async fn a_side_question_copys_message_to_a_paused_helper_is_denied() {
        const COPY: &str = "0190a5d2-7c1e-7d3a-9b2f-4c8e6a1f3b09";
        let agent_tree: Arc<PortRegistration<Arc<dyn AgentTreeLookup>>> =
            Arc::new(PortRegistration::new("agent tree lookup"));
        agent_tree
            .register(Arc::new(Tree))
            .expect("the first registration");
        let (pauses, _run_control) = pauses_over(agent_tree);
        pauses
            .pause(HELD_CHILD, PausedRole::Helper, pause(), false)
            .expect("live helper");
        let mut copys_message = aimed_call(CODEX_SEND_MESSAGE_TOOL, "/root/caller/worker");
        copys_message.thread_id = COPY.to_owned();
        copys_message.owner.is_side_question = true;
        copys_message.root_thread_id = Some(COPY.to_owned());

        let answer = pauses
            .answer(&copys_message, &CancellationToken::new())
            .await
            .expect("the pauses never fail");

        assert_eq!(
            answer,
            Some(CodexHookAnswer::Deny {
                reason: HELD_TARGET_REASON.to_owned(),
            })
        );
    }
}
