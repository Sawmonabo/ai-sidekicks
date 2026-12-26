//! A side question runs one turn on an ephemeral, read-only copy. A live session diverts
//! the copy's frames before its own routing. A resting session uses a detached connection.
//! Each copy meters its own usage. A person's answer is delivered as
//! `session.sideQuestion.answered`. Another session's ask also disables project trust
//! and returns the answer only to the requester.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};

use serde_json::Value;
use serde_json::value::RawValue;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::methods::PROVIDER_WIRE_HANDLE_MAX_LEN;
use sidekicks_contracts::provider::driver::output_speed::ProviderOutputSpeedState;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::run::failure_cause::{RunFailureCause, RunRefusedOrigin};
use sidekicks_contracts::session::controls::events::SessionSideQuestionAnsweredPayload;
use sidekicks_contracts::session::controls::methods::{
    PermissionLevel, SideQuestionId, SideQuestionText,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::redaction::scrub_credentials;
use sidekicks_provider::driver::contract::error::{DriverError, bound_provider_words};
use sidekicks_provider::driver::delivery_dispatch::{DeliveryOrigin, dispatch_delivery};
use sidekicks_provider::driver::error_causes::{provider_failure_refusal, side_question_refusal};
use sidekicks_provider::driver::session_control::{AskSideQuestionParams, SideQuestionPurpose};
use sidekicks_provider::port::inbound_dispatch::InboundDispatch;
use sidekicks_provider::port::usage_sink::{MeteredUsage, MeteredUsageOwner};
use sidekicks_provider::run::delivery::{InboundDelivery, SessionScopedRow};
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::text_cut::cut_to_code_points;
use tokio::sync::{oneshot, watch};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::DESCRIPTOR;
use crate::app_server_protocol::{
    AskForApproval, THREAD_FORK_METHOD, TURN_COMPLETED_METHOD, TURN_START_METHOD, ThreadForkParams,
};
use crate::attachments::compose_codex_text_input;
use crate::delivery::memory::read_codex_error_kind;
use crate::exec_relay::session_environments::{
    SessionEnvironment, SessionEnvironmentKind, add_codex_session_environment,
};
use crate::hooks::pause::targets::AIMED_TOOLS;
use crate::mcp::session_table::{
    CodexLoadedServers, CodexSessionTableInput, compose_codex_session_table,
};
use crate::output_speed::read_codex_declared_tier;
use crate::permission_level::{codex_repository_root, compose_codex_profile_name};
use crate::service::command_line::compose_own_thread_unload;
use crate::service::registry::CodexServiceRegistry;
use crate::service::supervisor::CodexService;
use crate::service::supervisor::routing::read_codex_frame_thread_id;
use crate::service::supervisor::running_turns::CodexTurnLease;
use crate::service::trust::ThreadHooks;
use crate::session::detached_conversation::stop_detached_turn;
use crate::session::errors::CodexError;
use crate::session::establishment::mcp_read::{CodexServerRead, send_with_stale_name_resend};
use crate::session::side_questions::copy_turn::{
    CopyFrameReading, CopyTurn, CopyTurnFailure, CopyTurnMeter,
};
use crate::session::slots::unsubscribe_codex_thread;
use crate::session::state::CodexSessionRecord;
use crate::thread::settings::{
    CodexThreadSettings, CodexTurnStartParams, compose_codex_relay_environments,
    compose_codex_thread_fork_params, set_codex_project_config,
};
use crate::thread::view::{assert_active_permission_profile, read_thread, read_turn_id};
use crate::transport::connection::CodexAppServerConnection;

pub(crate) mod copy_turn;
pub(crate) mod resting_copy;
#[cfg(test)]
pub(crate) mod test_copies;

/// The `codexErrorInfo` arms of a turn Codex's policy refused.
const CODEX_POLICY_REFUSALS: [&str; 2] = ["cyberPolicy", "misalignmentPolicyViolation"];

/// A held switch must wait outside the session that delivers live copy replies.
pub(crate) enum CodexSideQuestionStart {
    /// Try the unchanged question on the current session after its pending login settles.
    WaitForLogin(watch::Receiver<usize>),
    /// The copy owns its lease and sends its own answer.
    Started(CodexSideQuestionAnswer),
}

/// What came of a side question whose copy was forked: its answer, once delivered, or why none
/// came. It closes unanswered when a close or the driver's shutdown stopped the copy.
pub(crate) struct CodexSideQuestionAnswer {
    reply: oneshot::Receiver<CodexSideQuestionOutcome>,
    // An abandoned session tool cancels its own copy only. A person's question keeps its turn.
    cancel: Option<Box<dyn FnOnce() + Send + Sync>>,
}

impl Drop for CodexSideQuestionAnswer {
    fn drop(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            cancel();
        }
    }
}

/// A side question's answer as delivered, or why none came.
pub(crate) type CodexSideQuestionOutcome = Result<FreeFormText<{ usize::MAX }>, CodexError>;
/// A frame of a side question's copy, taken before the session's routing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CodexDivertedFrame {
    /// The cost the frame metered, where it was a usage reading, filed under the session's
    /// binding as the lead's own.
    pub(crate) usage: Option<MeteredUsage>,
}

/// One side question being answered on its copy.
struct CodexSideQuestion {
    service: Arc<CodexService>,
    primary: Arc<CodexAppServerConnection>,
    session_id: SessionId,
    purpose: SideQuestionPurpose,
    // The session's binding, which the copy's cost is filed under.
    binding_id: RuntimeBindingId,
    provider_account_id: ProviderAccountId,
    side_question_id: SideQuestionId,
    question: SideQuestionText,
    // The model the copy runs, which a refusal names.
    model: String,
    // The copy's thread's meter, at its model and the tier its fork declared, based fresh.
    meter: CopyTurnMeter,
    answer: Option<String>,
    // Where what came of the question goes.
    answered: oneshot::Sender<CodexSideQuestionOutcome>,
    // Fires once the copy's session closed or the driver shut down before its turn ended.
    stop: Arc<CancellationToken>,
    // End the disconnect wait as soon as this exact question leaves the map.
    done: Option<tokio_util::sync::DropGuard>,
    // The copy's turn, once its start answered.
    turn_id: Option<String>,
    // The copy's turn counted among its service's running turns, once its start answered.
    turn_lease: Option<CodexTurnLease>,
}

/// What one frame of a copy did.
enum CopyFrameTaken {
    /// The frame was kept, with the cost it metered where it was a usage reading.
    Kept(Option<Box<MeteredUsage>>),
    /// The copy's turn ended, as the frame's turn reads where it carried one.
    Ended(Option<CopyTurn>),
}

/// The side questions of one Codex driver, by the copy's conversation.
pub(crate) struct CodexSideQuestions {
    /// Where an answer is delivered.
    dispatch: Arc<dyn InboundDispatch>,
    /// The driver's tasks, which its shutdown waits for; each answer is delivered on one.
    tasks: TaskTracker,
    /// The live copies answering, by the copy's conversation. Never held across an await.
    questions: Arc<Mutex<HashMap<String, CodexSideQuestion>>>,
    /// Every copy from before its fork. Taken before `questions` where both are held. Never held
    /// across an await.
    copy_stops: Arc<Mutex<CodexCopyStops>>,
}

/// The copies a close or the driver's shutdown stops from before their fork on.
struct CodexCopyStops {
    /// By side question: a live copy's until its fork answered, a resting one's until its
    /// answer's task ended.
    copies: HashMap<SideQuestionId, CodexCopyStop>,
    /// Set once the driver stopped every copy, so a copy asked for after it is stopped at once.
    is_closed: bool,
}

/// What stops a side question's copy when its session closes or the driver shuts down first.
struct CodexCopyStop {
    session_id: SessionId,
    stop: Arc<CancellationToken>,
}

impl CodexSideQuestions {
    /// The side questions, delivering each answer through `dispatch` as a task of `tasks`.
    pub(crate) fn new(dispatch: Arc<dyn InboundDispatch>, tasks: TaskTracker) -> Self {
        Self {
            dispatch,
            tasks,
            questions: Arc::default(),
            copy_stops: Arc::new(Mutex::new(CodexCopyStops {
                copies: HashMap::new(),
                is_closed: false,
            })),
        }
    }

    /// Asks `params`' question on a read-only copy of `record`'s conversation and answers, once
    /// Codex took its turn, where what came of it will go; it is never awaited on the session's
    /// task, which reads the copy's frames. A copy whose session closed while it was forked is let
    /// go with no turn started, one stopped while its turn started has the turn stopped, and one
    /// asked for after the driver stopped every copy is never forked; each closes its answer
    /// unanswered. Fails as the fork's reads, the fork, the add of the session's copy environment
    /// or the turn's request fail, and with `CodexError::Transport` when the copy does not run
    /// read-only; the copy is let go either way.
    pub(crate) async fn ask(
        &self,
        record: &CodexSessionRecord,
        services: &CodexServiceRegistry,
        params: &AskSideQuestionParams,
        stop: CancellationToken,
    ) -> Result<CodexSideQuestionStart, CodexError> {
        let service = Arc::clone(&record.service);
        let connection = service.connection()?;
        let lease = service.hold_payer(&record.provider_account_id, &connection);
        if let Some(held) = service.dependencies().switching.held_login() {
            return Ok(CodexSideQuestionStart::WaitForLogin(held));
        }
        let lease = lease?;
        let payment =
            resting_copy::CopyPayment::capture(&service, &record.provider_account_id, &connection)?;
        let stop = Arc::new(stop);
        let (answered, reply) = oneshot::channel();
        let mut answer = CodexSideQuestionAnswer {
            reply,
            cancel: None,
        };
        if !self.enter_copy(params, &stop) {
            return Ok(CodexSideQuestionStart::Started(answer));
        }
        // Frames of the copy that arrive before it is registered are held for it.
        let claim = service.begin_thread_claim();
        let forked = async {
            let mut settings = record.fresh_thread_settings(services).await?;
            settings.level = PermissionLevel::Readonly;
            let read_only_profile =
                compose_codex_profile_name(settings.level, &settings.profile_folders);
            let hook = copy_message_hook(&service).await?;
            let reply = request_copy_fork(
                &connection,
                hook.as_ref(),
                &settings,
                &record.thread_id,
                is_project_untrusted_for(params.purpose),
                &payment.guards(&stop),
            )
            .await?;
            let copy_thread_id = read_copy_thread_id(&service, &record.thread_id, &reply)?;
            Ok::<_, CodexError>((connection, reply, copy_thread_id, read_only_profile, hook))
        }
        .await;
        let (connection, reply, copy_thread_id, read_only_profile, hook) = match forked {
            Ok(forked) => forked,
            Err(error) => {
                self.remove_copy_stop(params.side_question_id);
                return Err(error);
            }
        };
        let model = record.thread_settings.model.clone();
        let tier = read_codex_declared_tier(record.session_id, &reply);
        let question = CodexSideQuestion::new(
            (Arc::clone(&service), Arc::clone(&connection)),
            record.provider_account_id.clone(),
            params,
            (&copy_thread_id, model, tier),
            Arc::clone(&stop),
            answered,
        );
        if let Err(error) =
            service.register_side_question_thread(copy_thread_id.clone(), params.session_id)
        {
            self.remove_copy_stop(params.side_question_id);
            return Err(error);
        }
        if !self.hand_over_live_copy(params.side_question_id, &copy_thread_id, question) {
            drop(claim);
            unsubscribe_codex_thread(&connection, &copy_thread_id).await;
            service.release_thread(&copy_thread_id);
            return Ok(CodexSideQuestionStart::Started(answer));
        }
        drop(claim);
        let started = async {
            assert_active_permission_profile(&reply, &read_only_profile, THREAD_FORK_METHOD)?;
            if let Some(hook) = hook {
                hook.confirm(&connection, &copy_thread_id, &reply).await?;
            }
            let environment_id = add_codex_session_environment(
                &service,
                &connection,
                SessionEnvironment {
                    session_id: params.session_id,
                    kind: SessionEnvironmentKind::Copy,
                },
            )
            .await?;
            if stop.is_cancelled() {
                return Ok(None);
            }
            if !service.serves_account_on(&record.provider_account_id, &connection) {
                return Err(resting_copy::changed_payer());
            }
            start_turn(
                &connection,
                &copy_thread_id,
                &environment_id,
                &record.thread_settings.working_directory,
                &record.thread_settings.skill_pack,
                &params.question,
                &payment.guards(&stop),
            )
            .await
            .map(|turn_id| Some((turn_id, lease)))
        }
        .await;
        let (turn_id, lease) = match started {
            Ok(Some(started)) => started,
            outcome => {
                let question = self.lock().remove(&copy_thread_id);
                if let Some(question) = question {
                    let_go_live_copy(copy_thread_id, question).await;
                }
                return outcome.map(|_| CodexSideQuestionStart::Started(answer));
            }
        };
        self.keep_live_turn(&copy_thread_id, turn_id, lease, payment)
            .await;
        if params.purpose == SideQuestionPurpose::SessionAsk {
            let questions = Arc::clone(&self.questions);
            let tasks = self.tasks.clone();
            answer.cancel = Some(Box::new(move || {
                if let Some(question) = take_copy(&questions, &copy_thread_id, &stop) {
                    question.stop.cancel();
                    tasks.spawn(let_go_live_copy(copy_thread_id, question));
                }
            }));
        }
        Ok(CodexSideQuestionStart::Started(answer))
    }

    /// Takes a frame of a side question's copy, `None` when it belongs to none. The copy's reply
    /// is kept, its usage metered, and its turn's end delivers the answer and lets the copy go
    /// off the caller's task. Never fails.
    pub(crate) fn divert(
        &self,
        owner: &CodexSessionRecord,
        method: &str,
        params: &RawValue,
    ) -> Option<CodexDivertedFrame> {
        let thread_id = read_codex_frame_thread_id(method, params)?;
        let mut questions = self.lock();
        let question = questions.get_mut(&thread_id)?;
        if !Arc::ptr_eq(&question.service, &owner.service)
            || !question.service.registered_on(&owner.inbound, &thread_id)
        {
            return None;
        }
        match question.take_frame(method, params) {
            CopyFrameTaken::Kept(usage) => Some(CodexDivertedFrame {
                usage: usage.map(|usage| *usage),
            }),
            CopyFrameTaken::Ended(turn) => {
                let question = questions
                    .remove(&thread_id)
                    .expect("the question was found under this lock");
                self.tasks.spawn(finish(
                    Arc::clone(&self.dispatch),
                    thread_id,
                    question,
                    turn,
                ));
                Some(CodexDivertedFrame { usage: None })
            }
        }
    }

    /// Lets go of every copy `session_id`'s side questions still hold, once its conversation
    /// closed: a live session's turn stopped and the copy let go off its service, a resting one's
    /// turn stopped on its own task, and one still forking or starting its turn let go by its ask,
    /// its turn stopped once started.
    pub(crate) async fn forget_session(&self, session_id: SessionId) {
        for copy in lock(&self.copy_stops).copies.values() {
            if copy.session_id == session_id {
                copy.stop.cancel();
            }
        }
        // Together, so a wedged service holds the close one let-go's bound, not one per copy.
        let let_go = self
            .take_live_copies(|question| question.session_id == session_id)
            .into_iter()
            .map(|(thread_id, question)| let_go_live_copy(thread_id, question));
        futures::future::join_all(let_go).await;
    }

    /// Stops every copy, as the driver shuts down, and every copy asked for after it, since their
    /// services may outlive the daemon, and nothing is delivered: a live one whose turn started
    /// has it stopped and is let go before this answers; a resting one's turn is stopped by its
    /// own task; one still forking or starting its turn is let go by its ask, which stops the turn
    /// once started while its service still has a connection, and logs the turn it cannot stop.
    pub(crate) async fn stop_every_copy(&self) {
        {
            let mut copy_stops = lock(&self.copy_stops);
            copy_stops.is_closed = true;
            for (_side_question_id, copy) in copy_stops.copies.drain() {
                copy.stop.cancel();
            }
        }
        let let_go = self
            .take_live_copies(|_question| true)
            .into_iter()
            .map(|(thread_id, question)| let_go_live_copy(thread_id, question));
        futures::future::join_all(let_go).await;
    }

    // Stops the live copies `is_stopped` picks, and takes out each whose turn started, to be let
    // go; one whose turn is still starting stays for its ask, which stops the turn once started.
    fn take_live_copies(
        &self,
        is_stopped: impl Fn(&CodexSideQuestion) -> bool,
    ) -> Vec<(String, CodexSideQuestion)> {
        self.lock()
            .extract_if(|_thread_id, question| {
                if !is_stopped(question) {
                    return false;
                }
                question.stop.cancel();
                question.turn_id.is_some()
            })
            .collect()
    }

    // Keeps the live copy's started turn `turn_id` in its entry; where a close or the driver's
    // shutdown stopped the copy while its turn started, stops the turn and lets the copy go.
    async fn keep_live_turn(
        &self,
        copy_thread_id: &str,
        turn_id: String,
        lease: CodexTurnLease,
        payment: resting_copy::CopyPayment,
    ) {
        let stopped = {
            let mut questions = self.lock();
            // A copy whose turn already ended was let go as it ended.
            let Some(question) = questions.get_mut(copy_thread_id) else {
                return;
            };
            question.turn_id = Some(turn_id);
            question.turn_lease = Some(lease);
            if !question.stop.is_cancelled() {
                let done = CancellationToken::new();
                question.done = Some(done.clone().drop_guard());
                let stop = Arc::clone(&question.stop);
                let id = copy_thread_id.to_owned();
                let live = Arc::downgrade(&self.questions);
                self.tasks.spawn(async move {
                    tokio::select! {
                        () = done.cancelled() => return,
                        () = payment.ended() => {}
                    }
                    if let Some(live) = live.upgrade()
                        && let Some(question) = take_copy(&live, &id, &stop)
                    {
                        let_go_live_copy(id, question).await;
                    }
                });
                return;
            }
            questions.remove(copy_thread_id)
        };
        if let Some(question) = stopped {
            let_go_live_copy(copy_thread_id.to_owned(), question).await;
        }
    }

    // Takes the live copy of `side_question_id` out of `copy_stops` and enters it as `question`
    // under that lock, so a close after it finds it there; `false` when a close took it first.
    fn hand_over_live_copy(
        &self,
        side_question_id: SideQuestionId,
        copy_thread_id: &str,
        question: CodexSideQuestion,
    ) -> bool {
        let mut copy_stops = lock(&self.copy_stops);
        if copy_stops.copies.remove(&side_question_id).is_none() || question.stop.is_cancelled() {
            return false;
        }
        let mut questions = self.lock();
        if questions.contains_key(copy_thread_id) {
            return false;
        }
        questions.insert(copy_thread_id.to_owned(), question);
        true
    }

    // Enters `params`' copy under its session before its fork, so a close meanwhile stops it; a
    // stop already fired, entering nothing, once the driver stopped every copy.
    fn enter_copy(&self, params: &AskSideQuestionParams, stop: &Arc<CancellationToken>) -> bool {
        let mut copy_stops = lock(&self.copy_stops);
        if stop.is_cancelled()
            || copy_stops.is_closed
            || copy_stops.copies.contains_key(&params.side_question_id)
            || self
                .lock()
                .values()
                .any(|q| q.side_question_id == params.side_question_id)
        {
            return false;
        }
        copy_stops.copies.insert(
            params.side_question_id,
            CodexCopyStop {
                session_id: params.session_id,
                stop: Arc::clone(stop),
            },
        );
        true
    }

    fn remove_copy_stop(&self, side_question_id: SideQuestionId) {
        lock(&self.copy_stops).copies.remove(&side_question_id);
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, CodexSideQuestion>> {
        lock(&self.questions)
    }
}

/// Starts the copy's one turn on `question`, its commands on the relay's environment
/// `environment_id` in `working_directory` as the session's own, and answers the turn's id.
pub(crate) async fn start_turn(
    connection: &CodexAppServerConnection,
    copy_thread_id: &str,
    environment_id: &str,
    working_directory: &Path,
    skill_pack: &Arc<sidekicks_provider::driver::session_pack::SkillPack>,
    question: &str,
    guards: &[&CancellationToken],
) -> Result<String, CodexError> {
    let reply = connection
        .request_guarded_start(
            TURN_START_METHOD,
            &CodexTurnStartParams {
                cyber_access_program: None,
                skill_pack: std::sync::Arc::clone(skill_pack),
                thread_id: copy_thread_id.to_owned(),
                input: vec![compose_codex_text_input(question.to_owned())],
                approvals_reviewer: None,
                collaboration_mode: None,
                model: None,
                client_user_message_id: None,
                turn_trigger: None,
                root_turn_id: None,
                output_schema: None,
                effort: None,
                service_tier: None,
                service_tier_for_turn: None,
                environments: Some(compose_codex_relay_environments(
                    environment_id,
                    working_directory,
                )),
            },
            guards,
        )
        .await?;
    read_turn_id(&reply, TURN_START_METHOD)
}

/// Waits for what came of a side question: its answer once delivered, and `None` once a close or
/// the driver's shutdown stopped its copy, with nothing delivered. Fails as the copy's turn gave no
/// answer: refused `session.sideQuestion.refused` where Codex's policy refused it.
pub(crate) async fn wait_for_side_question_answer(
    mut answer: CodexSideQuestionAnswer,
) -> Result<Option<FreeFormText<{ usize::MAX }>>, CodexError> {
    // A stopped copy drops its question unanswered.
    let result = (&mut answer.reply).await;
    answer.cancel = None;
    result.ok().transpose()
}

impl CodexSideQuestion {
    fn new(
        (service, primary): (Arc<CodexService>, Arc<CodexAppServerConnection>),
        provider_account_id: ProviderAccountId,
        params: &AskSideQuestionParams,
        (copy_thread_id, model, declared_tier): (&str, String, Option<ProviderOutputSpeedState>),
        stop: Arc<CancellationToken>,
        answered: oneshot::Sender<CodexSideQuestionOutcome>,
    ) -> Self {
        let meter = CopyTurnMeter::new(
            copy_thread_id.to_owned(),
            Some(&model),
            declared_tier.as_ref(),
        );
        Self {
            service,
            primary,
            session_id: params.session_id,
            purpose: params.purpose,
            binding_id: params.binding_id.clone(),
            provider_account_id,
            side_question_id: params.side_question_id,
            question: SideQuestionText(
                FreeFormText::new(params.question.clone())
                    .expect("a side question's text was checked where it came in"),
            ),
            model,
            meter,
            answer: None,
            answered,
            stop,
            done: None,
            turn_id: None,
            turn_lease: None,
        }
    }

    // Reads one frame of the copy: its reply is kept, its usage metered, and its turn's end
    // answered.
    fn take_frame(&mut self, method: &str, params: &RawValue) -> CopyFrameTaken {
        match self.meter.read_frame(method, params) {
            CopyFrameReading::Reply(text) => {
                self.answer = Some(text);
                CopyFrameTaken::Kept(None)
            }
            CopyFrameReading::Usage(delta) => CopyFrameTaken::Kept(Some(Box::new(MeteredUsage {
                session_id: self.session_id,
                binding_id: self.binding_id.clone(),
                owner: MeteredUsageOwner::Session,
                delta: *delta,
                provider_account_id: Some(self.provider_account_id.clone()),
            }))),
            CopyFrameReading::Ended(turn) => CopyFrameTaken::Ended(turn),
            CopyFrameReading::Other => CopyFrameTaken::Kept(None),
        }
    }
}

// Whether `purpose`'s copy runs with the session's folder untrusted: another session's ask must
// not run what the person pre-approved for their own work there.
fn is_project_untrusted_for(purpose: SideQuestionPurpose) -> bool {
    match purpose {
        SideQuestionPurpose::Person => false,
        SideQuestionPurpose::SessionAsk => true,
    }
}

// `thread/fork` of `thread_id` into a throwaway copy under `settings` on `connection`, sent over
// the servers the fork's own read loads, the session's folder untrusted where
// `is_project_untrusted`, and the reply. Fails as the reads or the request do.
async fn request_copy_fork(
    connection: &CodexAppServerConnection,
    hook: Option<&ThreadHooks>,
    settings: &CodexThreadSettings,
    thread_id: &str,
    is_project_untrusted: bool,
    guards: &[&CancellationToken],
) -> Result<Box<RawValue>, CodexError> {
    let purpose = if is_project_untrusted {
        CodexServerRead::UntrustedCopy
    } else {
        CodexServerRead::Disabled
    };
    send_with_stale_name_resend(
        connection,
        &settings.working_directory,
        purpose,
        move |loaded| async move {
            let mut fork = compose_copy_fork(settings, thread_id.to_owned(), &loaded);
            if let Some(hook) = hook {
                hook.apply(&mut fork.config);
            }
            set_codex_project_config(
                &mut fork.config,
                &settings.working_directory,
                !is_project_untrusted,
                &loaded,
                settings.level,
            )
            .await;
            connection
                .request_guarded_start(THREAD_FORK_METHOD, &fork, guards)
                .await
        },
    )
    .await
}

/// Reject a fork reply that would give a question control of the source or a live session.
pub(crate) fn read_copy_thread_id(
    service: &CodexService,
    source: &str,
    reply: &RawValue,
) -> Result<String, CodexError> {
    let id = read_thread(reply, THREAD_FORK_METHOD)?.id;
    if id == source || service.session_of_thread(&id).is_some() {
        return Err(CodexError::Transport {
            detail: "Codex did not open a separate conversation for the question.".to_owned(),
            cause: None,
        });
    }
    Ok(id)
}

// A copy has no tool servers. Give it only the check for calls aimed at another agent where
// the service itself runs no command hooks, including when joining an existing service.
async fn copy_message_hook(service: &CodexService) -> Result<Option<ThreadHooks>, CodexError> {
    ThreadHooks::for_copy(service, format!("^({})$", AIMED_TOOLS.join("|"))).await
}

// The fork of `thread_id` a side question's copy runs on: ephemeral, its turns left out, asking
// nothing, under the read-only profile, unloaded as soon as its last client leaves. A fork keeps
// none of the thread's inline profiles, so the copy carries the settings again; every server
// `loaded`, the fork's own read, names is switched off and no other is sent, so it reaches no tool
// server.
fn compose_copy_fork(
    settings: &CodexThreadSettings,
    thread_id: String,
    loaded: &CodexLoadedServers,
) -> ThreadForkParams {
    let mcp_servers = compose_codex_session_table(CodexSessionTableInput {
        tool_servers: &settings.tool_servers,
        loaded,
        unloaded_entries: &[],
        route: None,
        repository_root: codex_repository_root(&settings.profile_folders),
        is_copy_fork: true,
        // The copy switches every server off and starts none.
        sandbox_wrap: None,
    });
    let mut fork = compose_codex_thread_fork_params(
        settings,
        mcp_servers,
        loaded.is_legacy_memories_key_set(),
        thread_id,
    );
    fork.ephemeral = Some(true);
    fork.exclude_turns = Some(true);
    let (unload_key, unload_delay) = compose_own_thread_unload();
    fork.config
        .get_or_insert_default()
        .insert(unload_key, unload_delay);
    fork.approval_policy = Some(AskForApproval::Never);
    fork
}

// A late cancellation or disconnect can only take the copy it started.
fn take_copy(
    live: &Mutex<HashMap<String, CodexSideQuestion>>,
    id: &str,
    stop: &Arc<CancellationToken>,
) -> Option<CodexSideQuestion> {
    let mut questions = lock(live);
    if !Arc::ptr_eq(&questions.get(id)?.stop, stop) {
        return None;
    }
    questions.remove(id)
}

// Hold the id through interruption and unsubscribe, both on the original socket.
async fn let_go_live_copy(thread_id: String, question: CodexSideQuestion) {
    if !question.primary.is_closed() {
        if let Some(turn_id) = question.turn_id {
            stop_detached_turn(&question.primary, &thread_id, async { Ok(turn_id) }).await;
        }
        unsubscribe_codex_thread(&question.primary, &thread_id).await;
    }
    question.service.release_thread(&thread_id);
}

// Delivers the copy's answer and lets the copy go off its session's service.
async fn finish(
    dispatch: Arc<dyn InboundDispatch>,
    thread_id: String,
    question: CodexSideQuestion,
    turn: Option<CopyTurn>,
) {
    if !question.primary.is_closed() {
        unsubscribe_codex_thread(&question.primary, &thread_id).await;
    }
    question.service.release_thread(&thread_id);
    deliver_answer(&*dispatch, question, turn).await;
}

// Delivers the person's answer when the copy's turn completed with one, another session's to no
// stream, and answers the ask with what came of it. A NUL the answer holds is dropped, since the
// row's text carries none.
async fn deliver_answer(
    dispatch: &dyn InboundDispatch,
    question: CodexSideQuestion,
    turn: Option<CopyTurn>,
) {
    let CodexSideQuestion {
        session_id,
        purpose,
        provider_account_id,
        side_question_id,
        question,
        model,
        answer,
        answered,
        ..
    } = question;
    let answer = answer.and_then(|answer| FreeFormText::new(answer.replace('\0', "")).ok());
    let is_completed = CopyTurn::is_completed(turn.as_ref());
    let outcome = match answer {
        Some(answer) if is_completed => {
            match purpose {
                SideQuestionPurpose::Person => {
                    Box::pin(dispatch_delivery(
                        dispatch,
                        DeliveryOrigin {
                            provider: DESCRIPTOR.provider_id(),
                            provider_account_id: Some(provider_account_id),
                            raw_wire_type: Some(TURN_COMPLETED_METHOD),
                        },
                        InboundDelivery::SessionEvent {
                            row: SessionScopedRow::SideQuestionAnswered(
                                SessionSideQuestionAnsweredPayload {
                                    session_id,
                                    side_question_id,
                                    question,
                                    answer: answer.clone(),
                                },
                            ),
                        },
                    ))
                    .await;
                }
                // Returned to the asking session alone.
                SideQuestionPurpose::SessionAsk => {}
            }
            Ok(answer)
        }
        Some(_) | None => Err(unanswered(
            session_id,
            side_question_id,
            &model,
            turn.and_then(|turn| turn.error).as_ref(),
        )),
    };
    // An ask whose caller stopped waiting has no one left to tell.
    let _unheard = answered.send(outcome);
}

// Why a copy's turn on `model` gave no answer: refused `session.sideQuestion.refused` with Codex's
// error as the cause where Codex's policy refused the turn, else Codex's failure refused
// `provider.unavailable` in Codex's words.
fn unanswered(
    session_id: SessionId,
    side_question_id: SideQuestionId,
    model: &str,
    error: Option<&Value>,
) -> CodexError {
    let words = |member: &str| {
        error
            .and_then(|error| error.get(member))
            .and_then(Value::as_str)
            .filter(|words| !words.trim().is_empty())
            .map(scrub_credentials)
    };
    let refusal = read_codex_error_kind(error)
        .filter(|kind| CODEX_POLICY_REFUSALS.contains(&kind.as_str()))
        .map(|kind| RunFailureCause::Refused {
            origin: RunRefusedOrigin::Provider,
            // A model name no handle can carry names the provider instead, so a refusal stays one.
            model: wire_handle(model).unwrap_or_else(|| {
                wire_handle(DESCRIPTOR.provider_id().as_str())
                    .expect("a provider's id is a wire handle")
            }),
            sentence: words("message").as_deref().and_then(bound_provider_words),
            explanation: words("additionalDetails")
                .as_deref()
                .and_then(bound_provider_words),
            safety_category: wire_handle(&kind),
        });
    if let Some(cause) = refusal {
        return CodexError::Driver(DriverError::from(side_question_refusal(
            session_id,
            side_question_id,
            &cause,
        )));
    }
    let failure = CopyTurnFailure::of(error);
    CodexError::Driver(DriverError::from(provider_failure_refusal(
        &DESCRIPTOR.provider_id(),
        "Codex gave the side question no answer",
        RefusalCode::ProviderUnavailable,
        failure.provider_words().as_deref(),
        failure,
    )))
}

// `text` cut to a wire handle's cap; `None` where it is blank.
fn wire_handle(text: &str) -> Option<FreeFormText<PROVIDER_WIRE_HANDLE_MAX_LEN>> {
    FreeFormText::new(cut_to_code_points(text, PROVIDER_WIRE_HANDLE_MAX_LEN).to_owned()).ok()
}

#[cfg(test)]
mod tests;
