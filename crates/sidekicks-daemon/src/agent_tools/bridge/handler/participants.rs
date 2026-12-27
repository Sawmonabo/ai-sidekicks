//! Discussion addresses never enter the handle-based task or control paths.

use sidekicks_agent::tools::bridge::AgentMessageArguments;
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::callback_tools::host::CallbackToolPortError;
use sidekicks_provider::driver::callback_tool::{CallbackToolResult, CallbackToolStanding};
use sidekicks_provider::driver::contract::params_and_results::ObservedBinding;
use sidekicks_queue::service::BridgeMessage;
use sidekicks_session::agent_tree::agent_queue_handle;
use sidekicks_session::agent_tree::discussion::{Discussion, Participant, resolve_discussion};
use sidekicks_session::agent_tree::store::read_session_nodes;
use sidekicks_session::agents::entry::compose_agent_entry;
use sidekicks_session::interventions::mint_client_key;
use sidekicks_session::run::agent::read_session_lead;
use sidekicks_store::database::connection::read_pool::ReadLength;

use super::super::handles::list_open_bridge_handles;
use super::super::wait::WaitDeadline;
use super::super::{AgentBridge, BridgeResult};
use super::{
    AuthorizedCall, closed_handle, completed, failed, handle_number, start_refused, unknown_handle,
};

impl AgentBridge {
    pub(super) async fn participants(
        &self,
        session: SessionId,
        caller: RunId,
        others: Vec<AgentId>,
        standing: &CallbackToolStanding,
    ) -> BridgeResult<Vec<String>> {
        let queue = self.queue()?;
        let providers = self
            .providers
            .upgrade()
            .ok_or("the provider registry stopped")?;
        let bound = self.bound(session);
        let scope = standing.bridge_scope.clone();
        let targets = self
            .reads
            .read(ReadLength::Long, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                let lead = read_session_lead(&snapshot, &session, bound)?;
                let agents = others
                    .into_iter()
                    .chain(lead.map(|lead| lead.agent_id))
                    .map(agent_queue_handle);
                let helpers = read_session_nodes(&snapshot, session)?
                    .into_iter()
                    .map(|node| node.child_handle);
                let mut rows = Vec::new();
                for address in agents.chain(helpers) {
                    let Some(target) =
                        resolve_discussion(&snapshot, session, bound, caller, &address)?
                    else {
                        continue;
                    };
                    if let Some(scope) = &scope {
                        let agent =
                            compose_agent_entry(target.agent.clone(), ObservedBinding::default());
                        if !scope.allows_peer(&providers, &agent) {
                            continue;
                        }
                    }
                    rows.push(target);
                }
                Ok::<_, CallbackToolPortError>(rows)
            })
            .await?;
        // Read native ownership only after releasing the tree snapshot.
        let mut rows = Vec::new();
        for target in targets {
            if queue.accepts_discussion(&target).await {
                let state = if target.state.is_terminal() {
                    "idle"
                } else {
                    "active"
                };
                rows.push(format!(
                    "recipient {} · {} · {state} · message only",
                    target.route.recipient.as_str(),
                    label(&target),
                ));
            }
        }
        Ok(rows)
    }

    pub(super) async fn message(
        &self,
        request: AgentMessageArguments,
        grant: AuthorizedCall,
        deadline: WaitDeadline,
    ) -> BridgeResult<CallbackToolResult> {
        let AuthorizedCall {
            session,
            caller,
            standing,
            request_digest,
            cancel,
        } = grant;
        if !standing.can_message_agents || cancel.is_canceled() {
            return Ok(CallbackToolResult::expired());
        }
        let address = match (request.handle, request.recipient) {
            (Some(handle), None) => {
                let Some(number) = handle_number(&handle) else {
                    return Ok(unknown_handle(&handle));
                };
                let Some(peer) = self.resolve(session, caller, number).await? else {
                    return Ok(unknown_handle(&handle));
                };
                if peer.handle.close.is_some() {
                    return Ok(closed_handle(&handle));
                }
                agent_queue_handle(peer.handle.bridged_agent_id)
            }
            (None, Some(recipient)) => recipient,
            _ => return Ok(failed("Supply exactly one handle or recipient.".into())),
        };
        let bound = self.bound(session);
        let target = self
            .reads
            .read(ReadLength::Short, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                Ok::<_, CallbackToolPortError>(resolve_discussion(
                    &snapshot, session, bound, caller, &address,
                )?)
            })
            .await?;
        let Some(target) = target else {
            return Ok(failed(
                "That conversation is unavailable. Call agent_list for current recipients.".into(),
            ));
        };
        // Use the same exclusion as close and stop, also for helpers in that
        // conversation. The queue rechecks the target after acquiring its hold.
        let handle = list_open_bridge_handles(&self.reads, session)
            .await?
            .into_iter()
            .find(|handle| handle.bridged_agent_id == target.agent.agent_id);
        let hold = match handle {
            Some(handle) => Some(self.operations.acquire((session, handle.number)).await),
            None if matches!(target.participant, Participant::Direct(_)) => {
                return Ok(failed("That conversation is closed.".into()));
            }
            None => None,
        };
        let name = label(&target);
        let queue = self.queue()?;
        let message = BridgeMessage {
            content: request.message,
            key: standing
                .native_request_key
                .clone()
                .unwrap_or_else(mint_client_key),
            request_digest,
        };
        let receipt = queue
            .message_peer(target, message, standing.bridge_scope.clone(), cancel)
            .await;
        drop(hold);
        let item = match receipt {
            Ok(id) => id,
            Err(error) if error.is_canceled() && !standing.is_current() => {
                return Ok(CallbackToolResult::expired());
            }
            Err(error) if error.is_canceled() => {
                return Ok(failed(format!(
                    "{name} cannot take a direct message now. Call agent_list for current recipients."
                )));
            }
            Err(error) if start_refused(&error) => {
                return Ok(CallbackToolResult::Denied {
                    error: Some(error.to_string()),
                });
            }
            Err(error) => return Err(error.into()),
        };
        let delivered = tokio::select! {
            biased;
            () = standing.until_lost() => return Ok(CallbackToolResult::expired()),
            result = self.wait_for_delivery(session, item, deadline) => result?,
        };
        Ok(completed(if delivered {
            format!("Delivered to {name}.")
        } else {
            format!("Queued for {name}. Delivery is pending.")
        }))
    }
}

fn label(target: &Discussion) -> String {
    let name = match target.participant {
        Participant::Lead(_) => "lead",
        Participant::Direct(_) => target.agent.name.as_str(),
        Participant::Native(_) => target.helper_name.as_deref().unwrap_or("native helper"),
    };
    format!(
        "{} ({})",
        name.escape_debug(),
        target.agent.binding.provider_name
    )
}
