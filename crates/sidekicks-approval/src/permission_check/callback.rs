//! Bind a callback's destination before presenting or rejoining its card.

use std::fmt::Write as _;
use std::sync::Arc;

use serde_json::{Value, json};
use sidekicks_contracts::approval::ApprovalCategory;
use sidekicks_contracts::approval::holder::ApprovalHolder;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_provider::callback_tools::host::{
    CallbackToolApprovalBasis, CallbackToolApprovalOutcome, CallbackToolPortError,
};
use sidekicks_provider::driver::callback_tool::{
    BridgeTarget, CallbackToolInvocation, CallbackToolStanding,
};
use sidekicks_provider::driver::native_helpers::AGENT_RUN;
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_provider::port::permission_ask::ProviderAskAction;
use sidekicks_provider::run::posture::PendingToolAccess;
use sidekicks_session::queue_store::QueueItemReader;
use sidekicks_store::database::connection::read_pool::ReadLength;

use super::{DaemonCardAsk, PermissionCheck, ToolCallVerdict, digest_call_input};
use crate::callback_tool_approvals::deny_by_policy;

impl PermissionCheck {
    /// Apply the run's own level. A provider can cover its ordinary tool gate,
    /// but only a person's exact choice can authorize a new destination.
    pub(crate) async fn check_tool_call(
        &self,
        invocation: &CallbackToolInvocation,
        access: &PendingToolAccess,
        covered: Option<PermissionLevel>,
        standing: &mut CallbackToolStanding,
        provider: &ProviderId,
        providers: &ProviderRegistry,
    ) -> Result<ToolCallVerdict, CallbackToolPortError> {
        let session_id = invocation.session_id;
        let run_id = invocation.run_id;
        let level = access.level();
        let asks = match level {
            PermissionLevel::Sandboxed | PermissionLevel::Yolo => false,
            PermissionLevel::Readonly | PermissionLevel::Ask | PermissionLevel::Reviewed => {
                covered != Some(level)
            }
        };
        let tool_name = invocation.tool_name.as_str();
        let mut confirm_once = false;
        let mut prompt = None;
        if tool_name == AGENT_RUN && invocation.browser.is_none() {
            let args = &invocation.arguments;
            let model = args.get("model").and_then(Value::as_str);
            let effort = args.get("effort").and_then(Value::as_str);
            let overrides = model.is_some() || effort.is_some();
            let mut words = if let Some(name) = args.get("agent").and_then(Value::as_str) {
                let pack = providers
                    .session_packs
                    .require_port()?
                    .agents(session_id, provider.clone())
                    .await?;
                let mut matches = pack.into_iter().filter(|agent| agent.name == name);
                let Some(agent) = matches
                    .next()
                    .filter(|agent| agent.provider != *provider && matches.next().is_none())
                else {
                    return Ok(ToolCallVerdict::Settled(deny_by_policy(
                        "Choose one available Sidekick on another provider.",
                    )));
                };
                let picked_on = if overrides {
                    None
                } else {
                    let selected = agent.clone();
                    self.deps
                        .reads
                        .read(ReadLength::Short, move |reader| {
                            Ok::<_, CallbackToolPortError>(
                                QueueItemReader::new(reader)
                                    .available_agent_pick(session_id, run_id, &selected)?,
                            )
                        })
                        .await?
                };
                confirm_once = picked_on.is_none();
                let scope = if agent.project_id.is_some() {
                    "this project"
                } else {
                    "global"
                };
                let words = format!(
                    "Start {} on {} · {} · {}",
                    agent.display_name, agent.provider_display_name, scope, agent.name
                );
                standing.bridge_target = Some(Arc::new(BridgeTarget { agent, picked_on }));
                words
            } else if let Some(handle) = args.get("handle").and_then(Value::as_str) {
                confirm_once = overrides;
                format!("Give another task to {handle}")
            } else {
                return Ok(ToolCallVerdict::Settled(deny_by_policy(
                    "Choose a Sidekick or an open conversation.",
                )));
            };
            if let Some(model) = model {
                write!(words, " · Model {model}").expect("writing to a string");
            }
            if let Some(effort) = effort {
                write!(words, " · Effort {effort}").expect("writing to a string");
            }
            prompt = NonEmptyText::new(words);
        }
        if !standing.is_current() {
            return Ok(ToolCallVerdict::Settled(deny_by_policy(
                CallbackToolStanding::REFUSAL,
            )));
        }
        if !asks && !confirm_once {
            return Ok(ToolCallVerdict::Settled(
                CallbackToolApprovalOutcome::Allow {
                    basis: if standing.bridge_target.is_some() {
                        CallbackToolApprovalBasis::UserGrant
                    } else {
                        CallbackToolApprovalBasis::Policy
                    },
                },
            ));
        }
        let input = if let Some(target) = &standing.bridge_target {
            let agent = &target.agent;
            json!([
                agent.definition_id,
                agent.provider,
                agent.updated_at,
                invocation.arguments
            ])
        } else if let Some(target) = &standing.browser_target {
            json!([target.identity.to_string(), invocation.arguments])
        } else {
            Value::Object(invocation.arguments.clone())
        };
        Ok(self
            .ask_by_daemon_card(DaemonCardAsk {
                terminal: None,
                prompt,
                standing: Some(standing.clone()),
                step_cancel: None,
                session_id,
                holder: ApprovalHolder::Run { run_id },
                category: ApprovalCategory::ToolExecution,
                action: ProviderAskAction::Tool {
                    tool_name: tool_name.to_owned(),
                },
                confirm_once,
                card_words: tool_name.to_owned(),
                rule_subject: Some(tool_name.to_owned()),
                tool_server: None,
                requested_by: None,
                tool_call_id: Some(invocation.tool_call_id.clone()),
                input_digest: digest_call_input(tool_name, input),
            })
            .await?)
    }
}
