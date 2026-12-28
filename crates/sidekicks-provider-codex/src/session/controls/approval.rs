//! Send the stored reviewer assessment to the exact conversation that was blocked.
use std::collections::HashSet;
use std::sync::Arc;

use serde_json::Value;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::error_causes::session_process_unavailable;
use sidekicks_provider::driver::run_control::{DenialOverrideOutcome, OverrideDenialParams};
use sidekicks_std::mutex_lock::lock;

use super::{
    ApprovalReceipt, CodexSessionControls, IdleApproval, IdleConversation, PendingApproval,
};
use crate::app_server_protocol::{
    THREAD_APPROVE_GUARDIAN_DENIED_ACTION_METHOD, ThreadApproveGuardianDeniedActionParams,
};
use crate::lifecycle::CodexDriver;
use crate::run::turn_end_waiters::{CodexTurnEndDeadline, CodexTurnWait};
use crate::service::hook_listing::HookAdmission;
use crate::service::supervisor::CodexService;
use crate::service::supervisor::routing::CodexMultiAgentVersion;
use crate::session::calls::{CodexSessionReading, call_codex_session, wait_for_codex_turns};
use crate::session::errors::{CodexError, CodexUnansweredCause};
use crate::session::establishment::mcp_read::CodexCall;
use crate::session::inbound::{CodexHelperReopen, CodexSessionCall, CodexSessionInboundSender};
use crate::thread::view::request_thread_reading;
use crate::transport::connection::CODEX_REQUEST_TIMEOUT;

impl CodexDriver {
    /// Resolve the independent route before Codex accepts the one-use override. An idle
    /// agent already has a queue admission and cannot use the session lead's opener.
    pub(crate) async fn approve_denial(
        &self,
        params: OverrideDenialParams,
    ) -> Result<DenialOverrideOutcome, DriverError> {
        let parts = self.agents.approval_conversation(&params, self.parts()?)?;
        let opening = if let Some(owner) = &params.independent
            && let Some(binding) = &owner.opening
        {
            let handle = self
                .agents
                .opened_handle(owner.run_id, &binding.binding_id)
                .ok_or_else(|| session_process_unavailable(params.session_id))?;
            Some((owner.run_id, binding.clone(), handle))
        } else {
            None
        };
        if let Some(target) = parts.controls.override_denial(params).await? {
            let receipt = target
                .pending
                .as_ref()
                .map(|approval| Arc::clone(&approval.receipt));
            let continued = if let Some((run_id, binding, handle)) = opening {
                parts
                    .run_start
                    .start_approved_turn(run_id, &binding, Arc::new(target), Some(handle))
                    .await
            } else {
                parts.peer_delivery.continue_after_approval(target).await
            };
            if let Err(error) = continued {
                if let Some(receipt) = receipt {
                    match *lock(&receipt) {
                        ApprovalReceipt::Unsent => return Err(error.into()),
                        ApprovalReceipt::Unanswered => {
                            if matches!(error, CodexError::Unanswered { .. }) {
                                return Err(error.into());
                            }
                            return Err(CodexError::Unanswered {
                                method: THREAD_APPROVE_GUARDIAN_DENIED_ACTION_METHOD.to_owned(),
                                cause: CodexUnansweredCause::InvalidReply,
                            }
                            .into());
                        }
                        ApprovalReceipt::Accepted => {}
                    }
                }
                return Ok(DenialOverrideOutcome::ContinuationFailed(error.into()));
            }
        }
        Ok(DenialOverrideOutcome::Delivered)
    }
}

impl CodexSessionControls {
    /// Sends `Allow once` for a block Codex's reviewer made, with the review Codex sent as the
    /// block, on the conversation it was made in, returning the target for a follow-up
    /// if the native approval went to history. A resting helper defers that request
    /// until its own admission. An unloaded conversation is resumed first.
    /// On the session's own conversation a turn the daemon is stopping
    /// is waited out first, within the request deadline, past which this fails with
    /// `CodexError::SessionTurnInFlight`, nothing sent. Fails as the requests fail.
    pub(crate) async fn override_denial(
        &self,
        params: OverrideDenialParams,
    ) -> Result<Option<IdleApproval>, CodexError> {
        let ThreadApproveGuardianDeniedActionParams { thread_id, event } =
            serde_json::from_str(params.provider_denial.get()).map_err(|error| {
                CodexError::Transport {
                    detail: "The stored reviewer block does not read as JSON.".to_owned(),
                    cause: Some(Box::new(error)),
                }
            })?;
        let session_id = params.session_id;
        let inbound = self.slots.require_live(session_id)?;
        if thread_id.trim().is_empty()
            || event.get("status").and_then(Value::as_str) != Some("denied")
            || !event.get("action").is_some_and(Value::is_object)
        {
            return Err(CodexError::Transport {
                detail: "The stored reviewer block does not name a denied action and conversation."
                    .to_owned(),
                cause: None,
            });
        }
        let read_session = |thread_id: Option<String>| {
            call_codex_session(&inbound, |reply| CodexSessionCall::ReadSession {
                thread_id,
                reply,
            })
        };
        let initial = read_session(Some(thread_id.clone())).await?;
        let changed = || CodexError::Transport {
            detail: "The blocked action belongs to another conversation.".to_owned(),
            cause: None,
        };
        let is_helper = thread_id != initial.thread_id;
        if params.helper_parent.is_some() != is_helper
            || params
                .account_pin
                .as_ref()
                .is_some_and(|pin| pin != &initial.provider_account_id)
            || params.resume_handle.as_ref() != Some(&initial.thread_id)
        {
            return Err(changed());
        }
        let connection = initial.connection?;
        let hook_admission =
            HookAdmission::capture(&initial.service, &connection, &initial.provider_account_id)?;
        let reading = if is_helper {
            CodexSessionReading {
                connection: Ok(connection),
                ..initial
            }
        } else {
            // Sent into a turn the daemon is stopping, the approval would go with the input that
            // turn drops as it ends.
            let has_stopped = wait_for_codex_turns(
                &inbound,
                CodexTurnWait::StoppedTurns,
                Some(&CodexTurnEndDeadline::for_request()),
            )
            .await?;
            if !has_stopped {
                return Err(CodexError::SessionTurnInFlight { session_id });
            }
            let reading = read_session(Some(thread_id.clone())).await?;
            if thread_id != reading.thread_id
                || reading.provider_account_id != initial.provider_account_id
                || !Arc::ptr_eq(&initial.service, &reading.service)
                || !reading
                    .connection
                    .as_ref()
                    .is_ok_and(|current| Arc::ptr_eq(current, &connection))
            {
                return Err(changed());
            }
            hook_admission.verify(&reading.service)?;
            reading
        };
        if !is_helper && let Some(owner) = &params.independent {
            let matches = if owner.opening.is_some() {
                !reading.is_turn_in_flight
            } else {
                reading.is_turn_in_flight && reading.live_turn_runs.contains(&owner.run_id)
            };
            if !matches {
                return Err(changed());
            }
        }
        let sent = send_approval(
            reading,
            thread_id.clone(),
            event,
            &inbound,
            params,
            hook_admission,
        )
        .await;
        // A helper Codex no longer holds is let go whole on its session; a session that ended
        // meanwhile let it go with everything else, and the approval's own failure is the answer.
        if is_helper
            && let Err(error) = &sent
            && error.is_thread_not_found()
            && let Err(let_go_error) =
                call_codex_session(&inbound, |reply| CodexSessionCall::LetGoHelper {
                    helper_thread_id: thread_id,
                    reply,
                })
                .await
        {
            tracing::debug!(
                %session_id,
                error = &let_go_error as &(dyn std::error::Error + 'static),
                "a helper codex no longer holds went with its ended session"
            );
        }
        sent
    }
}

// An old block may name a previous lead. Only reopen a native child whose
// ancestry reaches the current conversation, including through nested helpers.
async fn send_approval(
    reading: CodexSessionReading,
    thread_id: String,
    event: Value,
    inbound: &CodexSessionInboundSender,
    params: OverrideDenialParams,
    hook_admission: Arc<HookAdmission>,
) -> Result<Option<IdleApproval>, CodexError> {
    let connection = reading.connection?;
    let service = reading.service;
    let call = CodexCall::new(&service, &reading.provider_account_id, &connection)?;
    let detail = "This approval does not belong to the open conversation.";
    let changed = || CodexError::Transport {
        detail: detail.to_owned(),
        cause: None,
    };
    // A loaded helper is already registered on this actor's root. Before
    // reattaching a resting helper, prove that same ancestry with Codex.
    if !reading.requested.loaded {
        let payer = call.hold()?;
        let mut seen = HashSet::new();
        let mut parent = None;
        let mut current = thread_id.clone();
        tokio::time::timeout(CODEX_REQUEST_TIMEOUT, async {
            while current != reading.thread_id {
                if !seen.insert(current.clone()) {
                    return Err(changed());
                }
                let next = request_thread_reading(&connection, &current, CODEX_REQUEST_TIMEOUT)
                    .await?
                    .filter(|thread| {
                        thread.id.as_ref() == Some(&current)
                            && (current != thread_id
                                || (thread.can_accept_direct_input
                                    && thread.multi_agent_version == CodexMultiAgentVersion::V1))
                    })
                    .and_then(|thread| thread.spawned_by)
                    .ok_or_else(changed)?;
                if current == thread_id {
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
        call_codex_session(inbound, |reply| CodexSessionCall::ReopenThread {
            thread_id: thread_id.clone(),
            source: CodexHelperReopen::Approval {
                parent,
                root: reading.thread_id.clone(),
                account: reading.provider_account_id.clone(),
                connection: Arc::clone(&connection),
            },
            reply,
        })
        .await??;
    }
    let _payer = call.hold()?;
    if !service.registered_on(inbound, &reading.thread_id)
        || !service.registered_on(inbound, &thread_id)
    {
        return Err(changed());
    }
    let running = if thread_id == reading.thread_id {
        reading.is_turn_in_flight
    } else {
        reading.requested.helper_turn_in_flight
    };
    hook_admission.verify(&service)?;
    let conversation = IdleConversation {
        session_id: inbound.session_id(),
        inbound: inbound.clone(),
        parent_run_id: params.helper_parent,
        last_turn_id: reading.requested.last_turn_id,
        posture: reading.execution_posture,
        hook_admission,
        thread_id,
        root_thread_id: reading.thread_id,
        provider_account_id: reading.provider_account_id,
        connection: Arc::clone(&connection),
    };
    let pending = PendingApproval {
        denied: params.run_id,
        bind_recipient: params.bind_recipient,
        receipt: Arc::new(std::sync::Mutex::new(ApprovalReceipt::Unsent)),
    };
    if running || conversation.parent_run_id.is_none() {
        let event = pending.send(&conversation, &service, event).await?;
        return Ok((!running).then_some(IdleApproval {
            conversation,
            event,
            pending: None,
        }));
    }
    Ok(Some(IdleApproval {
        conversation,
        event,
        pending: Some(pending),
    }))
}

impl PendingApproval {
    /// Bind the pending press to this process immediately before writing. If
    /// the actor disappears during the request its caller still holds the press.
    pub(crate) async fn send(
        self,
        target: &IdleConversation,
        service: &CodexService,
        event: Value,
    ) -> Result<Value, CodexError> {
        target.hook_admission.verify(service)?;
        let approval = ThreadApproveGuardianDeniedActionParams {
            event,
            thread_id: target.thread_id.clone(),
        };
        if !service.bind_approval(&target.connection, self.bind_recipient.as_ref()) {
            return Err(crate::session::slots::no_live_session_refusal(
                target.session_id,
            ));
        }
        *lock(&self.receipt) = ApprovalReceipt::Unanswered;
        let result = target
            .connection
            .request_guarded_start(
                THREAD_APPROVE_GUARDIAN_DENIED_ACTION_METHOD,
                &approval,
                &target.hook_admission.guards(),
            )
            .await;
        *lock(&self.receipt) = match &result {
            Ok(_) => ApprovalReceipt::Accepted,
            Err(CodexError::Unanswered { .. }) => ApprovalReceipt::Unanswered,
            Err(_) => ApprovalReceipt::Unsent,
        };
        result?;
        Ok(approval.event)
    }
}
