//! A registered steer for one admitted V1 helper. The actor chooses the turn,
//! the service confirms direct input and the writer checks ownership again.

use std::sync::Arc;

use sidekicks_contracts::provider::driver::capabilities::ExecutionPosture;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::run_control::SteerTurnEndedError;
use sidekicks_provider::run::posture::RunDelivery;

use super::{CodexSteerSend, CodexSteeredTurn, register_codex_steer_on_turn};
use crate::hooks::pause::CodexRunPauses;
use crate::run::routes::{CodexHelperRoute, CodexRunRoutes};
use crate::run::stopped_helpers::CodexStoppedHelpers;
use crate::service::hook_listing::HookAdmission;
use crate::service::supervisor::running_turns::CodexTurnLease;
use crate::session::calls::{CodexSessionCallDependencies, CodexSessionTask};
use crate::session::errors::CodexError;
use crate::session::helper_roles::effective_role;
use crate::session::inbound::CodexSessionInboundSender;
use crate::session::state::CodexSteerContent;
use crate::thread::view::{CodexThreadStatus, request_thread_reading};
use crate::transport::connection::CODEX_REQUEST_TIMEOUT;

pub(super) struct HelperSteer {
    route: CodexHelperRoute,
    routes: Arc<CodexRunRoutes>,
    pauses: Arc<CodexRunPauses>,
    held: bool,
    stops: Arc<CodexStoppedHelpers>,
    hooks: Arc<HookAdmission>,
    gate: RunDelivery,
    posture: ExecutionPosture,
}

/// Register only on the selected child. An expired admission, a different turn
/// or an interrupted helper cannot transfer its input to another conversation.
pub(crate) fn register(
    task: &mut CodexSessionTask<'_>,
    dependencies: &CodexSessionCallDependencies,
    run_id: RunId,
    route: CodexHelperRoute,
    pauses: Arc<CodexRunPauses>,
    held: bool,
    message_id: QueueItemId,
) -> Result<CodexSteerSend, DriverError> {
    let ended = || SteerTurnEndedError { run_id };
    let record = &mut *task.record;
    let thread = &route.thread_id;
    let turn_id = route.turn_id.as_ref().ok_or_else(ended)?;
    let runs = &dependencies.runs;
    if !route.can_steer_directly()
        || (route.is_interrupted_by_daemon && !held)
        || task.routing.gate().is_intended_close_signaled()
        || !task.routing.is_helper_thread(thread)
        || record.needs_turn_repair()
        || record.session_id != route.session_id
        || record.provider_account_id != route.provider_account_id
        || !runs.run_routes.controls_helper(run_id, &route)
        || !record
            .delivery
            .child_run_by_thread_id
            .get(thread)
            .is_some_and(|child| {
                child.hook_turn_id.as_ref() == Some(turn_id)
                    && child.binding_id == route.binding_id
                    && child.agent_id == record.lead_agent_id
                    && child
                        .admission
                        .as_ref()
                        .is_some_and(|admission| admission.run_id == run_id)
            })
    {
        return Err(ended().into());
    }
    let turn = CodexSteeredTurn {
        run_id,
        thread_id: thread.clone(),
        turn_id: turn_id.clone(),
        targeted_turn_id: turn_id.clone(),
    };
    let gate = RunDelivery::for_existing(&runs.execution_postures, record.session_id, run_id)
        .ok_or_else(ended)?;
    let posture = record.running_posture();
    if gate.current(run_id).as_ref() != Some(&posture) {
        return Err(ended().into());
    }
    let connection = record.service.connection()?;
    let hooks = HookAdmission::capture(&record.service, &connection, &route.provider_account_id)?;
    let mut send =
        register_codex_steer_on_turn(record, turn, message_id, CodexSteerContent::Helper(run_id))?;
    send.helper = Some(Box::new(HelperSteer {
        route,
        routes: Arc::clone(&runs.run_routes),
        pauses,
        held,
        stops: Arc::clone(&dependencies.forks.delivery.dependencies.stopped_helpers),
        hooks,
        gate,
        posture,
    }));
    Ok(send)
}

impl HelperSteer {
    pub(super) async fn prepare(
        &self,
        send: &CodexSteerSend,
        inbound: &CodexSessionInboundSender,
    ) -> Result<CodexTurnLease, CodexError> {
        self.verify(send, inbound)?;
        let payer = send
            .source
            .service
            .hold_existing_payer(&self.route.provider_account_id, &send.connection)?;
        let reading =
            request_thread_reading(&send.connection, &send.thread_id, CODEX_REQUEST_TIMEOUT)
                .await?;
        if !reading.is_some_and(|thread| {
            thread.accepts_helper_input(&send.thread_id, CodexThreadStatus::Active)
                && effective_role(
                    thread.multi_agent_version,
                    thread.agent_role.as_deref(),
                    self.route.role.as_deref(),
                ) == self.route.role.as_deref()
        }) {
            return Err(crate::session::slots::no_live_session_refusal(
                self.route.session_id,
            ));
        }
        Ok(payer)
    }

    pub(super) fn verify(
        &self,
        send: &CodexSteerSend,
        inbound: &CodexSessionInboundSender,
    ) -> Result<(), CodexError> {
        let service = &send.source.service;
        let session = self.route.session_id;
        let run_id = send.run_id;
        if !self.routes.controls_active_helper(run_id, &self.route)
            || self.pauses.thread_paused_for(&run_id).as_deref()
                != self.held.then_some(send.thread_id.as_str())
            || self
                .stops
                .is_stopped_at_token_limit(session, &send.thread_id)
            || self
                .stops
                .is_stopped_with_every_agent(session, &send.thread_id)
            || self.gate.current(run_id).as_ref() != Some(&self.posture)
            || !service.registered_on(inbound, &send.thread_id)
            || !service.serves_account_on(&self.route.provider_account_id, &send.connection)
        {
            return Err(CodexError::Driver(SteerTurnEndedError { run_id }.into()));
        }
        self.hooks.verify(service)
    }
}
