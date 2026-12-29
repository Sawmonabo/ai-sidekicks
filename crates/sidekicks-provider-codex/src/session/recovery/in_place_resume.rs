//! One conversation's resume in place, run on its session's task: the call that carries it there,
//! with the binding and function legs it resumes under, the turn ends the resume lists as over
//! that the daemon still owed the session, the person's answers carried to the lead a restart
//! held where a restart by the person or a send brought them, and the session's helpers reopened
//! on the new connection, each registered on its service first and, after a move, reopened by a
//! call of its own once the service that holds it loaded unloaded it, so the resume answers once
//! the lead is back; a later move takes over the waits an earlier one left.

use std::collections::HashMap;
use std::error::Error;
use std::sync::Arc;

use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_provider::driver::session_control::{
    DriverResumeResult, ProviderTurnAnswer, ResumedRunAnswer,
};
use sidekicks_provider::runtime_binding::resume::ResumeFunctionLegs;
use tokio::sync::watch;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use super::{CodexServiceRecovery, ResumeSource};
use crate::app_server_protocol::TurnItemsView;
use crate::notification_routing::CodexRoutedFrames;
use crate::run::turn_end_waiters::CodexRecordExit;
use crate::service::supervisor::{CodexService, CodexServiceId};
use crate::session::calls::{CodexSessionCallDependencies, CodexSessionTask};
use crate::session::establishment::continuation::CodexHeldLeadContinue;
use crate::session::establishment::helpers::{CodexReopenedHelper, order_parents_first};
use crate::session::establishment::resumed_thread::ReopenTarget;
use crate::session::establishment::{CodexInPlaceOutcome, CodexSessionEstablishment};
use crate::session::inbound::{CodexSessionCall, CodexSessionInbound, CodexSessionInboundSender};
use crate::session::lifecycle_call::{
    CodexLifecycleCall, call_codex_lifecycle, let_go_codex_session_record,
};
use crate::session::owed_turn_ends::{
    end_owed_codex_helper_turn, end_owed_codex_turns, read_codex_listed_turn,
};
use crate::session::slots::{CodexRecoveryGeneration, CodexSessionClaim};
use crate::session::state::CodexSessionRecord;
use crate::transport::connection::CodexAppServerConnection;
use crate::transport::diagnostics::CodexTransportDiagnostic;

impl CodexServiceRecovery {
    // What follows a resume run under `claim` on `service`, one rule for a recovery's resume and a
    // build move's: a conversation the live service refused, or whose binding could not be
    // opened, lets the session's record go, so it reads down, while one the service went down
    // under keeps it for that service's next recovery; the relaunch is reported under the claim;
    // and once the claim is let go, a failed resume tells the queue once that the session's
    // process is gone, so its next run opens it again. Answers the resume's result.
    pub(super) async fn settle_resumed(
        &self,
        service: &CodexService,
        inbound: &CodexSessionInboundSender,
        claim: CodexSessionClaim<'_>,
        outcome: CodexInPlaceOutcome,
    ) -> DriverResumeResult {
        let session_id = inbound.session_id();
        let mut result = outcome.result;
        if let Some(steer) = outcome.answer_steer {
            self.dependencies
                .answer_steers
                .send(steer, inbound, &mut result)
                .await;
        }
        let is_failed = matches!(result, DriverResumeResult::Failed { .. });
        if is_failed && !outcome.is_service_lost {
            let_go_codex_session_record(inbound, CodexRecordExit::ResumeRefused).await;
            claim.vacate();
        }
        let result = self
            .report_relaunch(service, &claim, session_id, result)
            .await;
        drop(claim);
        if is_failed && let Some(listener) = self.dependencies.process_gone.port() {
            listener.process_gone(session_id);
        }
        result
    }
}

/// Close admission on each agent's own slot in supervisor event order. The lead's
/// session directory never owns these queues, bindings or helper subscriptions.
pub(crate) fn resume_agents(
    service: &Arc<CodexService>,
    generation: CodexRecoveryGeneration,
) -> impl Future<Output = ()> + use<> {
    let connection = service.connection().ok();
    let agents: Vec<_> = service
        .attached_agents()
        .into_iter()
        .filter_map(|sender| {
            let slots = sender.agent_slots.as_ref()?.upgrade()?;
            slots.owe_resume(sender.session_id(), generation);
            Some((sender, slots))
        })
        .collect();
    let service = Arc::clone(service);
    async move {
        for (sender, slots) in agents {
            let session = sender.session_id();
            let claim = slots.claim_establishing(session).await;
            slots.settle_resume(session, generation);
            let (Ok(claim), Some(connection)) = (claim, &connection) else {
                continue;
            };
            if !claim.live().is_some_and(|live| live.same_receiver(&sender)) {
                continue;
            }
            let kept = call_codex_lifecycle(&sender, |reply| CodexLifecycleCall::ReopenAgent {
                connection: Arc::clone(connection),
                reply,
            })
            .await;
            if matches!(kept, Ok(false)) && service.has_primary(connection) {
                let_go_codex_session_record(&sender, CodexRecordExit::ResumeRefused).await;
                claim.vacate();
            }
        }
    }
}

/// One resume in place, as a call carries it to the session's task.
pub(crate) struct CodexInPlaceResumeCall {
    /// The establishment that resumes it.
    pub(crate) establishment: Arc<CodexSessionEstablishment>,
    /// The service it resumes on.
    pub(crate) service: Arc<CodexService>,
    /// The binding it resumes under, its cursor already open.
    pub(crate) binding_id: RuntimeBindingId,
    /// The function legs the session directory answered for the binding, which the resumed
    /// conversation reports on.
    pub(crate) function_legs: ResumeFunctionLegs,
    /// The original live dial, disconnected owner or previous writer.
    pub(crate) source: ResumeSource,
    /// The person's answers the session's held lead is owed, where a restart by the person or a
    /// send carries them.
    pub(crate) held_lead_continue: Option<CodexHeldLeadContinue>,
    /// The conversations a move let go on the service it left, `None` for a resume on the service
    /// the conversation already ran on.
    pub(crate) released: Option<CodexReleasedConversations>,
}

impl CodexInPlaceResumeCall {
    /// A surviving agent keeps its binding and status sink across a reconnect.
    pub(crate) fn for_agent(
        record: &CodexSessionRecord,
        establishment: &Arc<CodexSessionEstablishment>,
    ) -> Option<Self> {
        Some(Self {
            establishment: Arc::clone(establishment),
            service: Arc::clone(&record.service),
            binding_id: record.binding_id.clone()?,
            function_legs: ResumeFunctionLegs {
                on_mcp_server_status: record.on_mcp_server_status.clone(),
            },
            source: ResumeSource::Recovered,
            held_lead_continue: None,
            released: None,
        })
    }
}

/// The conversations a move let go, each waited for on the service that holds it loaded, off the
/// session's task, before its helper is reopened on the new service, since Codex refuses a
/// helper's reopen while another service holds it loaded.
pub(crate) struct CodexReleasedConversations {
    /// Each conversation let go, its lead's aside, by the service that holds it loaded: the one
    /// the move left, or the one an earlier move left for a helper it still waited for.
    pub(crate) loaded_on: HashMap<String, Arc<CodexService>>,
    /// When the wait gives up and the reopen goes ahead, Codex deciding.
    pub(crate) deadline: Instant,
    /// The driver's tracked tasks, which the waits run on.
    pub(crate) tasks: TaskTracker,
}

/// The helpers a move still waits to reopen, which the session's record keeps, each by its
/// conversation with the service that holds it loaded, `None` where none does. Dropped, as a
/// later move takes them over or the record goes, it ends every one of those waits.
#[derive(Default)]
pub(crate) struct CodexHelperReopenWaits {
    /// Ends the waits, set as this drops.
    stop: CancellationToken,
    /// Each helper not reopened yet, with the service that holds it loaded.
    loaded_on_by_thread_id: HashMap<String, Option<Arc<CodexService>>>,
}

// One helper whose child run is bound: its conversation, its child run and the run beneath which
// it runs.
#[expect(
    clippy::struct_field_names,
    reason = "each member is an id, named for what it identifies"
)]
struct BoundHelper {
    thread_id: String,
    run_id: RunId,
    parent_run_id: RunId,
}

/// Ends the waits an earlier move left on `record` and answers each helper they had not reopened
/// that a service still holds loaded, by that service, for the move that takes them over; run on
/// the session's task before that move lets the session's conversations go, so a reopen that ran
/// first is let go with them and one queued after is passed over.
pub(crate) fn take_codex_helper_reopen_waits(
    record: &mut CodexSessionRecord,
) -> HashMap<String, Arc<CodexService>> {
    let mut waits = std::mem::take(&mut record.helper_reopen_waits);
    std::mem::take(&mut waits.loaded_on_by_thread_id)
        .into_iter()
        .filter_map(|(thread_id, loaded_on)| Some((thread_id, loaded_on?)))
        .collect()
}

/// Resumes the session's conversation in place on the session's task, then ends each turn the
/// session still owed an end that the resume lists as over: its `turn/completed` was sent while
/// the daemon was not connected, and Codex sends none again. Once resumed, each helper whose child
/// run is still bound is reopened, since Codex attaches a running helper only to the connections
/// open as it started, and one whose newest turn is over has its owed end routed; after a move,
/// each is reopened by a call of its own on the session's task once the service that holds it
/// unloaded it, or its wait ran out, so no call to the session waits behind an unload, and a move
/// whose new service was lost reopens them so on the service the record still names. The person's
/// answers the call carries go to the held lead as an adoption carries them, its answer in the
/// outcome set still running where they reached it. Answers the resume's outcome and the frames
/// its routing released.
pub(crate) async fn resume_codex_session_in_place(
    task: &mut CodexSessionTask<'_>,
    dependencies: &CodexSessionCallDependencies,
    resume: CodexInPlaceResumeCall,
) -> (CodexInPlaceOutcome, CodexRoutedFrames) {
    let CodexInPlaceResumeCall {
        establishment,
        service,
        binding_id,
        function_legs,
        source,
        held_lead_continue,
        released,
    } = resume;
    let held_lead_continue = held_lead_continue.filter(|held| {
        !held.cancel.is_cancelled()
            && held.thread == task.record.thread_id
            && held.agent_id == task.record.lead_agent_id
            && held.account == task.record.provider_account_id
            && Arc::ptr_eq(&task.record.service, &service)
    });
    let mut resumed = establishment
        .resume_in_place(
            task,
            service,
            binding_id,
            function_legs,
            held_lead_continue.is_some(),
            source,
        )
        .await;
    if resumed.outcome.kept_refusal.is_some() {
        return (resumed.outcome, resumed.routed);
    }
    let mut routed = resumed.routed;
    routed.extend(
        end_owed_codex_turns(
            &mut *task.routing,
            &dependencies.forks.delivery,
            &mut *task.record,
            &resumed.listed_turns,
        )
        .await,
    );
    let is_resumed = matches!(resumed.outcome.result, DriverResumeResult::Resumed { .. });
    if let Some(connection) = resumed.connection.as_deref()
        && let Some(held) = &held_lead_continue
    {
        resumed.outcome.answer_steer = establishment
            .continue_held_lead_in_place(
                task.record,
                connection,
                resumed.status,
                &resumed.listed_turns,
                held,
                &mut resumed.outcome.result,
            )
            .await;
    }
    // A scheduled steer now holds the original admission through its own write.
    task.record.thread_settings.hook_admission = None;
    match (released, resumed.connection.as_deref()) {
        // A move whose new service was lost keeps the record on the service it was on, so the
        // helpers it let go are reopened there; any other failure lets the record go.
        (Some(released), _) if is_resumed || resumed.outcome.is_service_lost => {
            reopen_released_codex_helpers(task, released);
        }
        (None, Some(connection)) => {
            // A wake without named runs already compares all live runs in the directory.
            // A named resume must include the helpers this same dial reopened too.
            let mut answers = match &mut resumed.outcome.result {
                DriverResumeResult::Resumed { runs, .. } if !runs.is_empty() => Some(runs),
                DriverResumeResult::Resumed { .. }
                | DriverResumeResult::Failed { .. }
                | DriverResumeResult::Deferred { .. } => None,
            };
            for helper in list_bound_codex_helpers(task) {
                routed.extend(
                    reopen_bound_codex_helper(
                        task,
                        dependencies,
                        connection,
                        &helper,
                        answers.as_deref_mut(),
                    )
                    .await,
                );
            }
        }
        (Some(_), _) | (None, None) => {}
    }
    (resumed.outcome, routed)
}

/// Reopens the helper `thread_id` on the session's connection, a move's unload wait over, where
/// the session still runs on the service `service_id` the move reopens it on, the record still
/// waits to reopen it and still binds its child run, and routes its owed end where its newest
/// turn is over. A refused reopen is logged. Answers the frames the end produced.
pub(crate) async fn reopen_released_codex_helper(
    task: &mut CodexSessionTask<'_>,
    dependencies: &CodexSessionCallDependencies,
    thread_id: &str,
    service_id: CodexServiceId,
) -> CodexRoutedFrames {
    // The session moved on to another service, or a later move took the wait over.
    if task.record.service.id() != service_id
        || task
            .record
            .helper_reopen_waits
            .loaded_on_by_thread_id
            .remove(thread_id)
            .is_none()
    {
        return CodexRoutedFrames::default();
    }
    let Some(helper) = list_bound_codex_helpers(task)
        .into_iter()
        .find(|helper| helper.thread_id == thread_id)
    else {
        // Its child run ended while its unload was waited for.
        return CodexRoutedFrames::default();
    };
    let Some(connection) = read_session_connection(task) else {
        return CodexRoutedFrames::default();
    };
    reopen_bound_codex_helper(task, dependencies, &connection, &helper, None).await
}

impl Drop for CodexHelperReopenWaits {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

// The helpers whose child runs the record still binds, parents first.
fn list_bound_codex_helpers(task: &CodexSessionTask<'_>) -> Vec<BoundHelper> {
    let bound = task
        .record
        .delivery
        .child_run_by_thread_id
        .iter()
        .filter_map(|(thread_id, child)| {
            let bound = child.bound.as_ref()?;
            Some(BoundHelper {
                thread_id: thread_id.clone(),
                run_id: bound.child_run_id,
                parent_run_id: bound.parent_run_id,
            })
        })
        .collect();
    order_parents_first(
        bound,
        |helper| helper.run_id,
        |helper| Some(helper.parent_run_id),
    )
}

// The session's connection, or `None`, logged, when its service went away.
fn read_session_connection(task: &CodexSessionTask<'_>) -> Option<Arc<CodexAppServerConnection>> {
    match task.record.service.connection() {
        Ok(connection) => Some(connection),
        Err(error) => {
            tracing::warn!(
                session_id = %task.record.session_id,
                error = &error as &(dyn Error + 'static),
                "the codex service went away before the session's helpers were reopened"
            );
            None
        }
    }
}

// Waits, off the session's task, for each conversation `released` names to unload on the service
// that holds it loaded, or its deadline, each helper on a task of its own, then queues that
// helper's reopen on the session's service as a call of its own once its parent's is queued, so a
// parent is loaded before its helper is reopened and no helper waits on another's unload. The
// record keeps the waits, which end with it or once a later move takes them over.
fn reopen_released_codex_helpers(
    task: &mut CodexSessionTask<'_>,
    released: CodexReleasedConversations,
) {
    let inbound = task.record.inbound.clone();
    let reopen_on = task.record.service.id();
    let CodexReleasedConversations {
        mut loaded_on,
        deadline,
        tasks,
    } = released;
    let mut waits = CodexHelperReopenWaits::default();
    let mut queued_by_run_id: HashMap<RunId, watch::Receiver<bool>> = HashMap::new();
    // Parents first, so each parent's signal is there before its helpers look for it.
    for helper in list_bound_codex_helpers(task) {
        let (queued, is_queued) = watch::channel(false);
        let parent_queued = queued_by_run_id.get(&helper.parent_run_id).cloned();
        queued_by_run_id.insert(helper.run_id, is_queued);
        let unloading_on = loaded_on.remove(&helper.thread_id);
        waits
            .loaded_on_by_thread_id
            .insert(helper.thread_id.clone(), unloading_on.clone());
        let inbound = inbound.clone();
        let wait = async move {
            let thread_id = helper.thread_id;
            let is_unloaded = match unloading_on {
                Some(service) => service.await_unloaded(&thread_id, deadline).await,
                None => true,
            };
            if !is_unloaded {
                // Another client, such as a terminal the person joined, still holds it on the
                // service it was let go on; the reopen goes ahead and Codex decides.
                CodexTransportDiagnostic::ConversationUnloadTimedOut {
                    thread_id: thread_id.clone(),
                }
                .report();
            }
            if let Some(mut parent_queued) = parent_queued {
                // A parent whose task ended without queuing its reopen lets its helpers go ahead.
                let _parent_ended = parent_queued
                    .wait_for(|is_queued| *is_queued)
                    .await
                    .map(drop);
            }
            let call = CodexSessionCall::ReopenHelper {
                thread_id,
                service_id: reopen_on,
            };
            // The session's task ended where the push fails, so no helper of it is reopened.
            if inbound.push(CodexSessionInbound::Call(call)).is_ok() {
                // A parent with no helper waiting on it has no one to tell.
                let _unwatched = queued.send(true);
            }
        };
        let stop = waits.stop.clone();
        tasks.spawn(async move {
            // The stop first, so a wait taken over or left with its record reads nothing more.
            tokio::select! {
                biased;
                () = stop.cancelled() => {}
                () = wait => {}
            }
        });
    }
    task.record.helper_reopen_waits = waits;
}

// Reopens one bound helper on `connection`, registered on the session's service, and routes its
// owed end where the reopen shows its newest turn over; a refused reopen is logged.
async fn reopen_bound_codex_helper(
    task: &mut CodexSessionTask<'_>,
    dependencies: &CodexSessionCallDependencies,
    connection: &CodexAppServerConnection,
    helper: &BoundHelper,
    answers: Option<&mut Vec<ResumedRunAnswer>>,
) -> CodexRoutedFrames {
    let record = &*task.record;
    let session_id = record.session_id;
    let service = Arc::clone(&record.service);
    let adoption = service.begin_request_adoption(std::slice::from_ref(&helper.thread_id));
    match record
        .reopen_thread(
            &dependencies.forks.services,
            connection,
            &helper.thread_id,
            TurnItemsView::NotLoaded,
            ReopenTarget::RestoreHelper(
                record
                    .delivery
                    .child_run_by_thread_id
                    .get(&helper.thread_id)
                    .and_then(|child| child.role.as_deref()),
            ),
        )
        .await
        .map(|reply| CodexReopenedHelper::of_reply(&reply))
    {
        Ok(CodexReopenedHelper {
            newest_turn: Some(newest),
            settings,
            ..
        }) => {
            let Some(child) = record
                .delivery
                .child_run_by_thread_id
                .get(&helper.thread_id)
            else {
                return CodexRoutedFrames::default();
            };
            if child
                .hook_turn_id
                .as_ref()
                .is_some_and(|id| id != &newest.id)
            {
                return CodexRoutedFrames::default();
            }
            let admitted = child
                .admission
                .as_ref()
                .is_some_and(|admission| admission.run_id == helper.run_id);
            task.record
                .delivery
                .helper_settings
                .entry(helper.thread_id.clone())
                .or_default()
                .refresh(settings);
            service.reconcile_turn(&helper.thread_id, &newest);
            drop(adoption);
            if admitted && let Some(status) = read_codex_listed_turn(&newest.turn).status {
                // The original turn start need not be replayed on a new connection.
                dependencies
                    .forks
                    .delivery
                    .start_next_own_run(task.record, &helper.thread_id, &newest.id)
                    .await;
                if let Some(answers) = answers {
                    let turn = if status.is_terminal() {
                        ProviderTurnAnswer::EndedByProvider
                    } else {
                        ProviderTurnAnswer::StillRunning
                    };
                    answers.push(ResumedRunAnswer {
                        run_id: helper.run_id,
                        turn,
                    });
                }
            }
            end_owed_codex_helper_turn(
                &mut *task.routing,
                &dependencies.forks.delivery,
                &mut *task.record,
                &helper.thread_id,
                &newest,
            )
            .await
        }
        Ok(CodexReopenedHelper {
            newest_turn: None, ..
        }) => CodexRoutedFrames::default(),
        Err(error) => {
            tracing::warn!(
                session_id = %session_id,
                run_id = %helper.run_id,
                thread_id = %helper.thread_id,
                error = &error as &(dyn Error + 'static),
                "codex refused the reopen of a helper after its service's recovery"
            );
            CodexRoutedFrames::default()
        }
    }
}
