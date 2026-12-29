//! Messages to one helper, identified by its handle within the session.

use sidekicks_agent::definition::run_start_resolution::{
    AgentResolutionError, AgentResolutionTarget, resolve_agent,
};
use sidekicks_contracts::agent::definition::binding::AgentBindingOverrides;
use sidekicks_contracts::agent::definition::{AgentDefinitionId, AgentId};
use sidekicks_contracts::agent::tree::{AgentTreeMember, ChildHandle};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::orchestration::{
    AgentRunCreateRequest, AgentRunCreateResponse, AgentRunRejectedPayload,
    LiveAgentRunCreateRequest, OrchestrationRefusalReason,
};
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::run::children::{
    AgentChildRunControlRefusedReason, AgentChildRunSteerRequest,
};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::{AgentQueueItemCreateResponse, MessageContent, QueueItemId};
use sidekicks_contracts::run::queued::{
    AgentRunQueuedNewState, AgentRunQueuedPayload, ChildRunProvenance,
    RunQueuedResolvedAgentPayload,
};
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::id::{ClientUuid, mint_uuid_v7};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::not_found::agent::agent_not_found;
use sidekicks_ipc::not_found::session::session_not_found;
use sidekicks_provider::driver::contract::error::{DriverError, bound_provider_words};
use sidekicks_provider::driver::contract::params_and_results::ObservedBinding;
use sidekicks_provider::outbound_text::OutboundTextOrigin;
use sidekicks_session::agent_tree::controls::ChildRunControlError;
use sidekicks_session::agent_tree::discussion::{Discussion, Participant};
use sidekicks_session::agent_tree::lookup::read_helper_by_subagent_id;
use sidekicks_session::agent_tree::read::resolve_child;
use sidekicks_session::agent_tree::{
    agent_queue_handle, can_steer_native, child_queue_agent, latest_child_run,
};
use sidekicks_session::agents::entry::compose_agent_entry;
use sidekicks_session::agents::projection::read_agent_row;
use sidekicks_session::directory::lookups::session_exists;
use sidekicks_session::queue_store::limits::LimitRelease;
use sidekicks_session::queue_store::{
    HelperFollowup, NewQueueItem, QueueItemBody, QueueItemReader, QueueItemRecord, QueueMessageBody,
};
use sidekicks_session::run::agent::RunAgentReader;
use sidekicks_session::run::read::{RunStateReader, read_run_through};
use sidekicks_session::run::refusals::RunRefusal;
use sidekicks_std::keyed_lock::KeyHold;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::events::session::read::session_read_bound;

use super::receipts::{SendKey, SendRequest};
use super::{RunQueue, created_response_of};
use crate::admission::Dispatch;
use crate::admission::agent::{
    ChildContinuation, HelperParent, helper_followup, require_child_target,
};
use crate::error::QueueError;
use crate::read;
use crate::recorder::{SendRoute, session_agent_queued};
use crate::refusals::{conversation_unavailable, queue_item_not_found};
use crate::send::{QueueSendItem, QueueSendMessage, SendDestination, SendTarget};

mod message;
mod start;
pub use start::{AgentRunStart, BridgeRecipient};
use start::{BridgeAdmission, check_destination};

/// A message from a calling agent, addressed to an open conversation.
pub struct BridgeMessage {
    /// The caller's instruction.
    pub content: MessageContent,
    /// The provider call key or a fresh key for this single send.
    pub key: ClientUuid,
    /// The original operation when keyed by the provider.
    pub request_digest: Option<Sha256Hex>,
}

// A new turn in an existing child conversation keeps its parent, including a workflow parent.
struct ChildFollowup {
    steer: Option<SendKey>,
    previous: RunId,
    discussion: Option<Box<Discussion>>,
    release: Option<LimitRelease>,
    helper: Option<Box<HelperFollowup>>,
    replaces: Option<QueueItemId>,
}

impl RunQueue {
    /// Sends, edits or retries one message on the selected child's transcript.
    pub async fn steer_child(
        &self,
        request: AgentChildRunSteerRequest,
        device_id: DeviceId,
    ) -> Result<AgentQueueItemCreateResponse, QueueError> {
        let hold = self.session_lock.hold_checked(request.session_id).await?;
        self.steer_under_hold(hold, request, device_id, None).await
    }

    /// Select the route once before admission. A failed hand cannot change recipients.
    pub(super) async fn steer_under_hold(
        &self,
        hold: KeyHold<'_, SessionId>,
        request: AgentChildRunSteerRequest,
        device_id: DeviceId,
        release: Option<LimitRelease>,
    ) -> Result<AgentQueueItemCreateResponse, QueueError> {
        let key = SendKey::new(
            request.client_idempotency_key.clone(),
            SendRequest::Steer(&request, &device_id, release.is_some()),
        );
        let AgentChildRunSteerRequest {
            session_id,
            child_handle,
            content,
            client_idempotency_key,
            replaces_queue_item_id,
        } = request;
        if let Some(saved) = key.read_for(&self.pool, session_id, true).await? {
            if saved.device_id.as_ref() != Some(&device_id)
                || saved.child_handle.as_ref() != Some(&child_handle)
            {
                return Err(queue_item_not_found(saved.id).into());
            }
            return Ok(created_response_of(saved));
        }
        self.refuse_unchangeable(session_id).await?;
        let handle = child_handle.clone();
        let read_bound = session_read_bound(&*self.read_damaged_from_sequence, &session_id, None);
        let (mut run_id, mut state, provenance, node) = self
            .pool
            .read(ReadLength::Short, move |reader| {
                if !session_exists(reader, &session_id)? {
                    return Err(ChildRunControlError::SessionNotFound { session_id });
                }
                let target = if let Some(agent_id) = child_queue_agent(&handle) {
                    let run = latest_child_run(reader, session_id, agent_id, read_bound)?;
                    if run.is_some_and(|run| !run.can_steer) {
                        return Err(ChildRunControlError::Refused {
                            reason: AgentChildRunControlRefusedReason::ChildEnded,
                        });
                    }
                    run.map(|run| (run.run_id, run.state, run.provenance, None))
                } else if let Some(child) = resolve_child(reader, &session_id, &handle)? {
                    if child.state == RunState::Stopped {
                        let trigger = read_helper_by_subagent_id(
                            reader,
                            session_id,
                            &child.node.provider_name,
                            child.node.subagent_id.as_str(),
                        )?
                        .and_then(|helper| helper.own_run_stop_trigger);
                        if !can_steer_native(child.state, trigger) {
                            return Err(ChildRunControlError::Refused {
                                reason: AgentChildRunControlRefusedReason::ChildEnded,
                            });
                        }
                    }
                    Some((
                        child.node.own_run_id,
                        child.state,
                        ChildRunProvenance::ProviderSubagent,
                        Some(child.node),
                    ))
                } else {
                    None
                };
                target.ok_or(ChildRunControlError::ChildNotFound {
                    child_handle: handle,
                })
            })
            .await
            .map_err(|error| QueueError::Child(Box::new(error)))?;
        if let Some(end) = &release
            && end.run_id != run_id
        {
            return Err(RunRefusal::NotFound { run_id: end.run_id }.into());
        }
        let mut resumes_held = state == RunState::Interrupted
            && match provenance {
                ChildRunProvenance::BridgeRun => true,
                ChildRunProvenance::WorkflowStep => false,
                ChildRunProvenance::ProviderSubagent => {
                    self.admission.has_held_helper(run_id).await?
                }
            };
        let mut target = child_queue_agent(&child_handle);
        let mut helper = None;
        if let Some(node) = node {
            if !state.is_terminal() || resumes_held {
                if !self
                    .providers
                    .lookup(&node.provider_name)?
                    .can_steer_helper(run_id, OutboundTextOrigin::HumanText)
                {
                    return Err(direct_input_unavailable());
                }
            } else {
                let Some((parent, driver)) = self.admission.helper_parent(&node).await? else {
                    return Err(direct_input_unavailable());
                };
                if driver.has_held_helper(run_id) {
                    return Err(direct_input_unavailable());
                }
                let Some(followup) = helper_followup(driver.as_ref(), &node, &content, &parent)
                else {
                    let item = child_message(
                        session_id,
                        run_id,
                        child_handle,
                        content,
                        key.clone(),
                        Some(device_id),
                        None,
                    );
                    let saved = self
                        .steer_idle_helper(hold, item, key, replaces_queue_item_id, release)
                        .await?;
                    return Ok(created_response_of(saved));
                };
                helper = Some(Box::new(followup));
                match parent {
                    HelperParent::Agent {
                        agent_id,
                        run_id: owner,
                        state: status,
                        can_continue,
                    } => {
                        target = Some(agent_id);
                        run_id = owner;
                        state = status;
                        resumes_held = state == RunState::Interrupted && can_continue;
                    }
                    HelperParent::Lead => {
                        let provider_account_id = self
                            .admission
                            .helper_lead_account(session_id, &node.provider_name)
                            .await?;
                        let mut body = QueueMessageBody::words(content);
                        body.followup = helper;
                        let message = QueueSendMessage {
                            item_id: QueueItemId::try_from(mint_uuid_v7())
                                .expect("a minted UUID is a queue item id"),
                            destination: SendDestination::Addressed(provider_account_id),
                            run_config: self.admission.lead_run_config(session_id).await?,
                            body,
                            client_idempotency_key: key,
                        };
                        let written = match replaces_queue_item_id {
                            Some(id) => {
                                Box::pin(self.sends.replace(&hold, id, message, device_id)).await?
                            }
                            None => {
                                self.sends
                                    .send(
                                        &hold,
                                        QueueSendItem::person(message, device_id),
                                        release.map(SendTarget::Limit),
                                    )
                                    .await?
                            }
                        };
                        let held = self.delivery.is_lead_held(session_id);
                        drop(hold);
                        if let Some((id, run)) = written.resumes
                            && !held
                        {
                            self.resume_paused_run(id, run.version, None).await;
                        }
                        return Ok(created_response_of(written.item));
                    }
                }
            }
        }
        if state.is_terminal() && !resumes_held {
            let target_agent_id = target.ok_or_else(direct_input_unavailable)?;
            drop(hold);
            let request = AgentRunCreateRequest::Agent(LiveAgentRunCreateRequest {
                session_id,
                target_agent_id,
                parent_run_id: None,
                config: None,
                content,
                client_idempotency_key,
            });
            let (_, saved) = self
                .dispatch(
                    AgentRunStart::Device { request, device_id },
                    Some(ChildFollowup {
                        steer: Some(key),
                        previous: run_id,
                        discussion: None,
                        release,
                        helper,
                        replaces: replaces_queue_item_id,
                    }),
                )
                .await?;
            return Ok(created_response_of(saved));
        }
        let item = child_message(
            session_id,
            run_id,
            child_handle,
            content,
            key,
            Some(device_id),
            helper,
        );
        let route = if resumes_held {
            SendRoute::InterruptedChild
        } else {
            SendRoute::LiveRun
        };
        let attempted = item.id;
        let saved = self
            .sends
            .send_child(&hold, item, replaces_queue_item_id, route, release, None)
            .await?;
        if saved.id != attempted || self.admission.reached_limit(session_id).await?.is_some() {
            return Ok(created_response_of(saved));
        }
        if resumes_held {
            self.lifecycle.settle_ended_run(session_id, run_id);
        } else if !matches!(state, RunState::Queued | RunState::Starting) {
            self.delivery.accept_send(&hold, &saved, run_id).await?;
        }
        let run = read_run_through::<QueueError>(&self.pool, run_id).await?;
        drop(hold);
        if let Some(run) =
            run.filter(|run| matches!(run.state, RunState::Paused | RunState::Pausing))
        {
            self.resume_paused_run(run_id, run.version, None).await;
        }
        // The hand can fail before the provider accepts it. Answer the reason in this call
        // without waiting for the helper's next tool hook.
        if !matches!(state, RunState::Queued | RunState::Starting) {
            if self.delivery.is_handed(&saved.id) {
                self.delivery.settle(session_id).await;
            }
            let settled = read::item::<QueueError>(&self.pool, saved.id)
                .await?
                .ok_or_else(|| queue_item_not_found(saved.id))?;
            return Ok(created_response_of(settled));
        }
        Ok(created_response_of(saved))
    }
}

fn direct_input_unavailable() -> QueueError {
    conversation_unavailable(AgentChildRunControlRefusedReason::DirectInputUnavailable).into()
}

fn child_message(
    session_id: SessionId,
    run_id: RunId,
    child_handle: ChildHandle,
    content: MessageContent,
    key: SendKey,
    device_id: Option<DeviceId>,
    followup: Option<Box<HelperFollowup>>,
) -> NewQueueItem {
    let mut message = QueueMessageBody::words(content);
    message.followup = followup;
    NewQueueItem {
        id: QueueItemId::try_from(mint_uuid_v7()).expect("a minted UUID is a queue item id"),
        session_id,
        target_run_id: run_id,
        child_handle: Some(child_handle),
        device_id,
        client_idempotency_key: Some(key.id),
        request_digest: key.digest,
        body: QueueItemBody::Message(message),
        replaces_queue_item_id: None,
        now: WireInstant::now(),
    }
}

impl RunQueue {
    /// Resolves the requested agent and its tools before atomically queueing a run and its first
    /// instruction. A repeated call answers the run kept by the first write.
    pub async fn create_agent_run(
        &self,
        request: AgentRunStart,
    ) -> Result<AgentRunCreateResponse, QueueError> {
        let (created, _) = self.dispatch(request, None).await?;
        Ok(created)
    }

    // New runs retain their resolved dispatch through the first queue write.
    // Keep that state out of callers that normally steer an existing turn.
    fn dispatch(
        &self,
        request: AgentRunStart,
        mut followup: Option<ChildFollowup>,
    ) -> impl Future<Output = Result<(AgentRunCreateResponse, QueueItemRecord), QueueError>> {
        Box::pin(async move {
            let (
                session_id,
                target,
                definition,
                requested_parent,
                config,
                content,
                key,
                device_id,
                bridge,
            ) = match request {
                AgentRunStart::Device { request, device_id } => {
                    let key = followup
                        .as_mut()
                        .and_then(|prior| prior.steer.take())
                        .unwrap_or_else(|| {
                            let id = match &request {
                                AgentRunCreateRequest::Agent(start) => {
                                    &start.client_idempotency_key
                                }
                                AgentRunCreateRequest::Definition(start) => {
                                    &start.client_idempotency_key
                                }
                            };
                            SendKey::new(id.clone(), SendRequest::Start(&request, &device_id))
                        });
                    match request {
                        AgentRunCreateRequest::Agent(request) => (
                            request.session_id,
                            Some(request.target_agent_id),
                            None,
                            request.parent_run_id,
                            request.config,
                            request.content,
                            key,
                            Some(device_id),
                            None,
                        ),
                        AgentRunCreateRequest::Definition(request) => (
                            request.session_id,
                            None,
                            Some((request.target_definition_id, request.binding)),
                            request.parent_run_id,
                            request.config,
                            request.content,
                            key,
                            Some(device_id),
                            None,
                        ),
                    }
                }
                AgentRunStart::Bridge {
                    session_id,
                    caller,
                    recipient,
                    message,
                    task,
                    scope,
                    cancel,
                } => {
                    let (target, destination) = match recipient {
                        BridgeRecipient::Open(id) => (Some(id), None),
                        BridgeRecipient::New(destination) => (None, Some(destination)),
                    };
                    (
                        session_id,
                        target,
                        None,
                        Some(caller),
                        None,
                        message.content,
                        SendKey {
                            id: message.key,
                            digest: message.request_digest,
                        },
                        None,
                        Some(BridgeAdmission {
                            task,
                            destination,
                            scope,
                            cancel,
                        }),
                    )
                }
            };
            if let Some(saved) = self
                .saved_dispatch(session_id, &key, device_id.as_ref())
                .await?
            {
                return Ok(saved);
            }
            self.refuse_unchangeable(session_id).await?;
            let preparation = self.resolve_dispatch(
                session_id,
                requested_parent,
                target,
                definition,
                bridge.as_ref(),
                followup.as_ref(),
            );
            // Stop polling preparation on caller loss, but always settle an admitted queue write.
            let prepared = match &bridge {
                Some(grant) => grant
                    .cancel
                    .prepare(std::pin::pin!(preparation))
                    .await
                    .ok_or(QueueError::Canceled)?,
                None => preparation.await,
            };
            let (mut task, cancel, destination, scope) = match bridge {
                Some(grant) => (
                    Some(grant.task),
                    Some(grant.cancel),
                    grant.destination,
                    grant.scope,
                ),
                None => (None, None, None, None),
            };
            let hold = self.session_lock.hold_checked(session_id).await?;
            if let Some(saved) = self
                .saved_dispatch(session_id, &key, device_id.as_ref())
                .await?
            {
                return Ok(saved);
            }
            QueueError::check_admission(cancel.as_ref())?;
            let discussion = followup
                .as_mut()
                .and_then(|request| request.discussion.take());
            if let Some(expected) = discussion.as_deref() {
                self.check_discussion(expected).await?;
                if let Ok((_, dispatch)) = &prepared
                    && (!matches!(expected.participant, Participant::Direct)
                        || expected.agent.agent_id != dispatch.agent.agent_id
                        || expected.agent.binding != dispatch.agent.binding)
                {
                    return Err(QueueError::Canceled);
                }
            }
            if let Some(prior) = &followup
                && let Some(helper) = prior.helper.as_deref()
                && let Ok((_, dispatch)) = &prepared
            {
                self.admission
                    .check_helper_dispatch(session_id, helper, prior.previous, &dispatch.agent)
                    .await?;
            }
            let release = followup
                .as_ref()
                .and_then(|request| request.release.as_ref());
            if let Some(end) = release
                && !self.limit_target_is_current(&hold, end).await?
            {
                return Err(RunRefusal::NotFound { run_id: end.run_id }.into());
            }
            let prepared = match prepared {
                Ok((parent, dispatch)) => self
                    .admission
                    .check_child_start(&hold, parent, target)
                    .await
                    .map(|()| (parent, dispatch)),
                Err(error) => Err(error),
            };
            let (parent, dispatch) = match prepared {
                Ok(resolved) => resolved,
                Err(error) => {
                    let reason = if let QueueError::Refused(refusal) = &error {
                        if refusal.code == RefusalCode::SessionNotFound {
                            return Err(error);
                        }
                        refusal.code
                    } else if let QueueError::Driver(DriverError::Refused(refusal)) = &error {
                        refusal.code
                    } else if release.is_none()
                        && matches!(
                            &error,
                            QueueError::Driver(_) | QueueError::ProviderSession(_)
                        )
                    {
                        RefusalCode::ProviderUnavailable
                    } else {
                        return Err(error);
                    };
                    self.recorder
                        .record_rejection(
                            AgentRunRejectedPayload {
                                session_id,
                                target_agent_id: target,
                                parent_run_id: requested_parent,
                                reason: OrchestrationRefusalReason::new(reason.as_str().to_owned())
                                    .expect("a refusal code fits the wire"),
                                detail: bound_provider_words(&error.to_string()),
                            },
                            release,
                            cancel,
                        )
                        .await?;
                    return Err(error);
                }
            };
            let run_id = RunId::try_from(mint_uuid_v7()).expect("a minted UUID is a run id");
            let cancel = match (scope, cancel) {
                (Some(scope), Some(cancel)) => {
                    let (cancel, grant) = scope.guard(
                        &self.providers,
                        &dispatch.agent,
                        target.map(|_| session_id),
                        Some(&dispatch.prepared.create_params),
                        cancel,
                    )?;
                    task.as_mut().ok_or(QueueError::Canceled)?.grant = Some(Box::new(grant));
                    Some(cancel)
                }
                (_, cancel) => cancel,
            };
            let parent_run_id = Some(parent);
            let reached_by = Some(ChildRunProvenance::BridgeRun);
            let effective_run_config = match config {
                Some(config) => Some(config),
                None => self.admission.lead_run_config(session_id).await?,
            };
            let admitted_provider_account_id = dispatch.account.clone();
            let queued = if let Some(agent_id) = target {
                session_agent_queued(
                    session_id,
                    run_id,
                    agent_id,
                    parent_run_id,
                    admitted_provider_account_id,
                    effective_run_config,
                )
            } else {
                AgentRunQueuedPayload::ResolvedAgent(Box::new(RunQueuedResolvedAgentPayload {
                    session_id,
                    run_id,
                    run_version: SafeInt::ZERO,
                    new_state: AgentRunQueuedNewState::Value,
                    agent_id: None,
                    resolved_agent: dispatch.agent.clone(),
                    provider_child: None,
                    workflow: None,
                    parent_run_id,
                    reached_by,
                    effective_run_config,
                    admitted_model_family: None,
                    admitted_provider_account_id,
                }))
            };
            let (helper, replaces, release) = followup.map_or((None, None, None), |followup| {
                (followup.helper, followup.replaces, followup.release)
            });
            let handle = helper.as_ref().map_or_else(
                || agent_queue_handle(dispatch.agent.agent_id),
                |helper| helper.child_handle.clone(),
            );
            let mut item =
                child_message(session_id, run_id, handle, content, key, device_id, helper);
            let attempted = item.id;
            if let QueueItemBody::Message(message) = &mut item.body {
                message.bridge_task = task.map(Box::new);
                message.agent_message = discussion.map(|target| Box::new(target.route));
            }
            if let Some(destination) = destination {
                check_destination(&self.pool, session_id, parent, &dispatch, destination).await?;
            }
            let saved = self
                .sends
                .send_child(
                    &hold,
                    item,
                    replaces,
                    SendRoute::NewRun {
                        queued,
                        retry_turn: None,
                    },
                    release,
                    cancel,
                )
                .await?;
            if saved.id != attempted {
                // A competing insert already owns execution and its original run.
                return self.dispatch_receipt(saved).await;
            }
            self.admission
                .start_child(session_id, run_id, parent, Some(dispatch));
            Ok((
                AgentRunCreateResponse {
                    run_id,
                    state: RunState::Queued,
                    parent_run_id,
                },
                saved,
            ))
        })
    }

    async fn saved_dispatch(
        &self,
        session_id: SessionId,
        key: &SendKey,
        device: Option<&DeviceId>,
    ) -> Result<Option<(AgentRunCreateResponse, QueueItemRecord)>, QueueError> {
        let Some(item) = key.read_for(&self.pool, session_id, true).await? else {
            return Ok(None);
        };
        if item.device_id.as_ref() != device {
            return Err(queue_item_not_found(item.id).into());
        }
        self.dispatch_receipt(item).await.map(Some)
    }

    async fn dispatch_receipt(
        &self,
        item: QueueItemRecord,
    ) -> Result<(AgentRunCreateResponse, QueueItemRecord), QueueError> {
        let run_id = item
            .target_run_id
            .filter(|_| {
                item.child_handle
                    .as_ref()
                    .and_then(child_queue_agent)
                    .is_some()
                    || item
                        .body
                        .as_message()
                        .and_then(|body| body.followup.as_ref())
                        .is_some_and(|helper| !helper.through_lead)
            })
            .ok_or_else(|| queue_item_not_found(item.id))?;
        self.pool
            .read(ReadLength::Short, move |reader| {
                let run = RunStateReader::new(reader)
                    .read_run_parentage(&run_id)?
                    .ok_or(RunRefusal::NotFound { run_id })?;
                Ok::<_, QueueError>((
                    AgentRunCreateResponse {
                        run_id,
                        state: RunState::Queued,
                        parent_run_id: run.parent_run_id,
                    },
                    item,
                ))
            })
            .await
    }

    async fn resolve_dispatch(
        &self,
        session_id: SessionId,
        requested_parent: Option<RunId>,
        target: Option<AgentId>,
        definition: Option<(AgentDefinitionId, Option<AgentBindingOverrides>)>,
        bridge: Option<&BridgeAdmission>,
        followup: Option<&ChildFollowup>,
    ) -> Result<(RunId, Dispatch), QueueError> {
        let previous = followup.map(|request| request.previous);
        let bound = session_read_bound(&*self.read_damaged_from_sequence, &session_id, None);
        let (parent, ancestry, agent) = self
            .pool
            .read(ReadLength::Short, move |reader| {
                let reader = &reader.unchecked_transaction()?;
                if !session_exists(reader, &session_id)? {
                    return Err(QueueError::from(session_not_found(&session_id)));
                }
                let agent = target
                    .map(|id| {
                        let row = read_agent_row(reader, &id)?
                            .filter(|agent| agent.session_id == session_id)
                            .ok_or_else(|| QueueError::from(agent_not_found(&id)))?;
                        require_child_target(
                            reader,
                            session_id,
                            ChildContinuation::Agent(id),
                            bound,
                        )?;
                        Ok::<_, QueueError>(compose_agent_entry(row, ObservedBinding::default()))
                    })
                    .transpose()?;
                if let Some(run_id) = previous {
                    let parent = RunStateReader::new(reader)
                        .read_run_parentage(&run_id)?
                        .filter(|run| run.session_id == session_id)
                        .and_then(|run| run.parent_run_id)
                        .ok_or(RunRefusal::NotFound { run_id })?;
                    return Ok((parent, Vec::new(), agent));
                }
                let parent = if let Some(run_id) = requested_parent {
                    RunStateReader::new(reader)
                        .read_run_parentage(&run_id)?
                        .filter(|run| run.session_id == session_id)
                        .ok_or_else(|| DomainError::from(RunRefusal::NotFound { run_id }))?;
                    run_id
                } else {
                    QueueItemReader::new(reader)
                        .read_current_lead_run(&session_id)?
                        .ok_or_else(|| {
                            DomainError::new(
                                "A helper needs a parent run in this session.",
                                RefusalCode::AgentRunNotFound,
                            )
                        })?
                        .run_id
                };
                let parent_agent =
                    RunAgentReader::new(reader).read_agent_binding(&session_id, &parent)?;
                let mut ancestry = parent_agent.ancestry;
                ancestry.push(AgentTreeMember::Agent {
                    agent_id: parent_agent.agent_id,
                });
                Ok((parent, ancestry, agent))
            })
            .await?;
        let cancel = bridge.map(|grant| &grant.cancel);
        QueueError::check_admission(cancel)?;
        let agent = if let Some(agent) = agent {
            agent
        } else {
            let mut agent = if let Some(grant) = bridge {
                grant
                    .destination
                    .as_ref()
                    .ok_or(QueueError::Canceled)?
                    .resolved
                    .clone()
            } else {
                let (definition, binding) =
                    definition.expect("a device names a live agent or a saved definition");
                resolve_agent(
                    &self.pool,
                    &self.providers,
                    AgentResolutionTarget::Run(session_id, Some(definition)),
                    binding,
                )
                .await
                .map_err(AgentResolutionError::into_refusal)?
                .agent
            };
            agent.ancestry = ancestry;
            agent
        };
        let task = bridge.map(|grant| &grant.task);
        let narrow = bridge
            .filter(|_| target.is_none())
            .and_then(|grant| grant.scope.as_deref());
        self.lost_folders
            .refuse_lost_folder(session_id, None)
            .await?;
        let dispatch = self
            .admission
            .prepare_dispatch(session_id, agent, None, task, cancel, narrow)
            .await?;
        Ok((parent, dispatch))
    }
}
