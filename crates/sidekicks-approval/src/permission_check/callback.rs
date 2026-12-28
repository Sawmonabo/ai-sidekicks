//! Bind a callback's destination before presenting or rejoining its card.

use std::fmt::Write as _;
use std::sync::Arc;

use serde_json::{Value, json};
use sidekicks_agent::definition::run_start_resolution::{
    AgentResolutionError, AgentResolutionTarget, resolve_agent,
};
use sidekicks_agent::tools::bridge::AgentRunArguments;
use sidekicks_contracts::agent::definition::binding::{AgentBindingOverrides, ProviderToken};
use sidekicks_contracts::approval::ApprovalCategory;
use sidekicks_contracts::approval::holder::ApprovalHolder;
use sidekicks_contracts::provider::account::label::account_label;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queued::ChildRunProvenance;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_provider::account::resolver::registered_provider_account;
use sidekicks_provider::callback_tools::host::{
    CallbackToolApprovalBasis, CallbackToolApprovalOutcome, CallbackToolPortError,
};
use sidekicks_provider::driver::callback_tool::{
    BridgeChoice, BridgeOpening, BridgeTarget, CallbackToolInvocation, CallbackToolStanding,
};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::native_helpers::AGENT_RUN;
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_provider::port::permission_ask::ProviderAskAction;
use sidekicks_provider::run::posture::PendingToolAccess;
use sidekicks_session::agent_tree::child_queue_agent;
use sidekicks_session::queue_store::QueueItemReader;
use sidekicks_session::run::read::RunStateReader;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_workspace::working_folder::read_working_folder;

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
            let args: AgentRunArguments =
                serde_json::from_value(Value::Object(invocation.arguments.clone()))?;
            let overrides = args.model.is_some() || args.effort.is_some();
            let mut words;
            if let Some(handle) = args.handle {
                confirm_once = overrides;
                words = format!("Give another task to {handle}");
                if let Some(model) = args.model {
                    write!(words, " · Model {}", model.as_str()).expect("writing to a string");
                }
                if let Some(effort) = args.effort {
                    write!(words, " · Effort {}", effort.as_str()).expect("writing to a string");
                }
            } else {
                let (choice, resolution, destination) = if let Some(name) = args.agent {
                    let pack = providers
                        .session_packs
                        .require_port()?
                        .agents(session_id, provider.clone())
                        .await?;
                    let mut matches = pack.into_iter().filter(|agent| agent.name == name);
                    let Some(agent) = matches.next().filter(|_| matches.next().is_none()) else {
                        return Ok(ToolCallVerdict::Settled(deny_by_policy(
                            "Choose one available Sidekick on another provider.",
                        )));
                    };
                    let scope = if agent.project_id.is_some() {
                        "this project"
                    } else {
                        "global"
                    };
                    words = format!(
                        "Start {} on {} · {} · {}",
                        agent.display_name, agent.provider_display_name, scope, agent.name
                    );
                    let resolution = AgentResolutionTarget::Bridge(
                        session_id,
                        agent.definition_id,
                        agent.updated_at.clone(),
                    );
                    let destination = agent.provider.clone();
                    (
                        BridgeChoice::Saved {
                            agent: Box::new(agent),
                            picked_on: None,
                        },
                        resolution,
                        destination,
                    )
                } else if let Some(id) = args.provider {
                    let Ok(driver) = providers.descriptor(&id) else {
                        return Ok(ToolCallVerdict::Settled(deny_by_policy(
                            "This provider is unavailable. Choose a registered provider.",
                        )));
                    };
                    words = format!("Start a general-purpose Sidekick on {}", driver.name);
                    (
                        BridgeChoice::General,
                        AgentResolutionTarget::Run(session_id, None),
                        id,
                    )
                } else {
                    return Ok(ToolCallVerdict::Settled(deny_by_policy(
                        "Choose a Sidekick, another provider or an open conversation.",
                    )));
                };
                if &destination == provider {
                    return Ok(ToolCallVerdict::Settled(deny_by_policy(
                        "Use the native subagent tools for your own provider.",
                    )));
                }
                let (choice, request_digest) = match self
                    .opening_request(invocation, standing, choice, overrides)
                    .await?
                {
                    OpeningRequest::Pending { choice, digest } => (choice, digest),
                    OpeningRequest::Committed(child) if standing.is_current() => {
                        standing.bridge_target = Some(BridgeTarget::Receipt(child));
                        return Ok(ToolCallVerdict::Settled(
                            CallbackToolApprovalOutcome::Allow {
                                basis: CallbackToolApprovalBasis::UserGrant,
                            },
                        ));
                    }
                    OpeningRequest::Committed(_) | OpeningRequest::Mismatch => {
                        return Ok(ToolCallVerdict::Settled(deny_by_policy(
                            "This call no longer matches the original subagent request.",
                        )));
                    }
                };
                confirm_once = !matches!(
                    &choice,
                    BridgeChoice::Saved {
                        picked_on: Some(_),
                        ..
                    }
                );
                let binding = AgentBindingOverrides {
                    provider_name: Some(
                        ProviderToken::new(destination.to_string())
                            .expect("a provider id fits a provider token"),
                    ),
                    model_id: args.model,
                    effort: args.effort.map(Some),
                    ..AgentBindingOverrides::default()
                };
                let resolve = resolve_agent(&self.deps.reads, providers, resolution, Some(binding));
                let result = tokio::select! {
                    biased;
                    () = standing.until_lost() => return Ok(ToolCallVerdict::Settled(
                        deny_by_policy(CallbackToolStanding::REFUSAL),
                    )),
                    result = resolve => result,
                };
                let resolved = match result {
                    Ok(result) => result.agent,
                    Err(
                        error @ (AgentResolutionError::Definition(_)
                        | AgentResolutionError::Refused(_)
                        | AgentResolutionError::MissingProvider
                        | AgentResolutionError::TargetChanged
                        | AgentResolutionError::Provider(
                            DriverError::Refused(_) | DriverError::ProviderAxisInvalid(_),
                        )),
                    ) => {
                        return Ok(ToolCallVerdict::Settled(deny_by_policy(&error.to_string())));
                    }
                    Err(error) => return Err(error.into()),
                };
                let driver = providers.descriptor(&destination)?;
                let pin = resolved.binding.provider_account_id.clone();
                let (payer, folder) = self
                    .deps
                    .reads
                    .read(ReadLength::Short, move |reader| {
                        let snapshot = reader.unchecked_transaction()?;
                        Ok::<_, CallbackToolPortError>((
                            pin.map(|account| {
                                registered_provider_account(&snapshot, &destination, &account)
                            })
                            .transpose()?,
                            read_working_folder(&snapshot, &session_id)?,
                        ))
                    })
                    .await?;
                if folder.working_folder.is_none() {
                    return Ok(ToolCallVerdict::Settled(deny_by_policy(
                        "Choose a working folder before starting a Sidekick.",
                    )));
                }
                if let Some(payer) = &payer {
                    if let Some(label) = account_label(
                        &payer.to_provider_account().label_fields(),
                        driver.name,
                        &driver.plan_words(),
                    ) {
                        write!(words, " · {label}").expect("writing to a string");
                    }
                } else {
                    words.push_str(" · Default account");
                }
                write!(words, " · Model {}", resolved.binding.model_id.as_str())
                    .expect("writing to a string");
                if let Some(effort) = &resolved.binding.effort {
                    write!(words, " · Effort {}", effort.as_str()).expect("writing to a string");
                }
                standing.bridge_target = Some(BridgeTarget::New(Arc::new(BridgeOpening {
                    choice,
                    request_digest,
                    resolved,
                    pinned_payer: payer,
                    folder,
                })));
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
        let input = if let Some(BridgeTarget::New(target)) = &standing.bridge_target {
            json!([
                target
                    .choice
                    .saved()
                    .map(|agent| (agent.definition_id, &agent.updated_at)),
                target.resolved.binding,
                target
                    .pinned_payer
                    .as_ref()
                    .map(|payer| (&payer.credential_generation, &payer.observed_auth_mode)),
                target.folder.place,
                target.folder.working_folder,
                target.folder.repository.as_ref().map(|repo| (
                    &repo.workspace_id,
                    &repo.workspace_updated_at,
                    &repo.repo_mount_id
                )),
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

    // Read the provider receipt and any unspent composer choice together.
    // A lost reply can return its own committed handle, never another start.
    async fn opening_request(
        &self,
        invocation: &CallbackToolInvocation,
        standing: &CallbackToolStanding,
        mut choice: BridgeChoice,
        overrides: bool,
    ) -> Result<OpeningRequest, CallbackToolPortError> {
        let session = invocation.session_id;
        let caller = invocation.run_id;
        let key = standing.native_request_key.clone();
        let digest = key
            .as_ref()
            .map(|_| invocation.bridge_digest(choice.saved()))
            .transpose()?;
        if key.is_none() && (overrides || choice.saved().is_none()) {
            return Ok(OpeningRequest::Pending { choice, digest });
        }
        self.deps
            .reads
            .read(ReadLength::Short, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                let queue = QueueItemReader::new(&snapshot);
                if let Some(key) = key
                    && let Some((item, stored)) = queue.receipt(&session, &key)?
                {
                    return Ok(
                        if let Some(child) = item.target_run_id
                            && item.device_id.is_none()
                            && item
                                .child_handle
                                .as_ref()
                                .and_then(child_queue_agent)
                                .is_some()
                            && stored.as_deref() == digest.as_ref().map(Sha256Hex::as_str)
                            && RunStateReader::new(&snapshot)
                                .read_run_parentage(&child)?
                                .is_some_and(|run| {
                                    run.session_id == session
                                        && run.parent_run_id == Some(caller)
                                        && run.reached_by == Some(ChildRunProvenance::BridgeRun)
                                })
                        {
                            OpeningRequest::Committed(child)
                        } else {
                            OpeningRequest::Mismatch
                        },
                    );
                }
                if !overrides && let BridgeChoice::Saved { agent, picked_on } = &mut choice {
                    *picked_on = queue.available_agent_pick(session, caller, agent)?;
                }
                Ok(OpeningRequest::Pending { choice, digest })
            })
            .await
    }
}

enum OpeningRequest {
    Pending {
        choice: BridgeChoice,
        digest: Option<Sha256Hex>,
    },
    Committed(RunId),
    Mismatch,
}
