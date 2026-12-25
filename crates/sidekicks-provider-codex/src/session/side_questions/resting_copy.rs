//! The copy of a Codex session at rest a side question runs on: forked from the stored
//! conversation on the account's service over a connection of its own, which only it reads, its
//! frames read until its turn ended, each usage reading recorded and priced, and its answer
//! delivered.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use sidekicks_contracts::provider::driver::output_speed::ProviderOutputSpeedState;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_provider::driver::session_control::{
    AskSideQuestionParams, ResumeSessionParams, SideQuestionPurpose,
};
use sidekicks_provider::port::inbound_dispatch::InboundDispatch;
use sidekicks_provider::port::usage_sink::UsageSink;
use sidekicks_provider::pricing::live::LivePricing;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::port_registration::PortRegistration;
use tokio::sync::{mpsc, oneshot};

use super::{
    CodexCopyStops, CodexSideQuestion, CodexSideQuestionAnswer, CodexSideQuestions,
    copy_message_hook, deliver_answer, is_project_untrusted_for, read_copy_thread_id,
    request_copy_fork, start_turn,
};
use crate::app_server_protocol::THREAD_FORK_METHOD;
use crate::exec_relay::session_environments::{
    HeldSessionEnvironment, SessionEnvironment, SessionEnvironmentKind,
    hold_codex_session_environment,
};
use crate::output_speed::read_codex_declared_tier;
use crate::permission_level::compose_codex_profile_name;
use crate::pricing::CodexRecorderPricing;
use crate::service::supervisor::CodexService;
use crate::session::detached_conversation::{
    CodexDetachedFrame, CodexDetachedFrames, file_received_usage, read_detached_turn,
    stop_detached_turn,
};
use crate::session::errors::CodexError;
use crate::session::establishment::CodexSessionEstablishment;
use crate::session::side_questions::copy_turn::SessionUsageFiling;
use crate::thread::view::assert_active_permission_profile;
use crate::transport::connection::CodexAppServerConnection;

/// A resting session's copy: the connection of its own it runs on, where that connection's
/// notifications arrive, its conversation, the model it runs, the tier its fork declared and the
/// session's copy environment its turn names, retired once the copy is dropped.
pub(crate) struct CodexRestingCopy {
    /// The service routing this copy's hook calls until its detached connection goes.
    service: Arc<CodexService>,
    /// The source project's plugin exclusions, re-read at the copy's actual turn.
    pub(crate) skill_pack: Arc<sidekicks_provider::driver::session_pack::SkillPack>,
    /// The connection of its own the copy runs on.
    pub(crate) connection: CodexAppServerConnection,
    /// Where that connection's notifications arrive.
    pub(crate) frames: mpsc::UnboundedReceiver<CodexDetachedFrame>,
    /// The copy's conversation.
    pub(crate) thread_id: String,
    /// The model the copy runs.
    pub(crate) model: String,
    /// The tier the copy's fork declared.
    pub(crate) declared_tier: Option<ProviderOutputSpeedState>,
    /// The folder the copy's turns run in.
    pub(crate) working_directory: PathBuf,
    /// The session's copy environment the copy's turn names.
    pub(crate) environment: HeldSessionEnvironment,
}

impl Drop for CodexRestingCopy {
    fn drop(&mut self) {
        self.service.release_thread(&self.thread_id);
    }
}

impl CodexSideQuestions {
    /// Asks `params`' question on a read-only copy of the resting session's stored conversation,
    /// which `resume` names with the session's settings and account: forked on the account's
    /// service, started now, over a connection of its own, each usage reading recorded through
    /// `usage` and priced through `pricing` at the copy's model and declared tier; answers,
    /// once Codex took its turn, where what came of it will go. The copy is let go with its
    /// connection once its turn ended, or once [`Self::forget_session`] or
    /// [`Self::stop_every_copy`] stopped it, its turn stopped where it started; a copy stopped
    /// closes its answer unanswered. Fails as `establishment` cannot compose the settings or start
    /// the service, as the connection, the fork, the add of the session's copy environment or the
    /// turn's request fails, and with `CodexError::Transport` when the copy does not run read-only.
    pub(crate) async fn ask_at_rest(
        &self,
        establishment: &CodexSessionEstablishment,
        resume: &ResumeSessionParams,
        params: &AskSideQuestionParams,
        usage: Arc<PortRegistration<Arc<dyn UsageSink>>>,
        pricing: Arc<LivePricing>,
    ) -> Result<CodexSideQuestionAnswer, CodexError> {
        let (answered, reply) = oneshot::channel();
        let stop = self.enter_copy(params);
        let mut answer = CodexSideQuestionAnswer {
            reply,
            cancel: None,
        };
        if params.purpose == SideQuestionPurpose::SessionAsk {
            let stop = stop.clone();
            let stops = Arc::clone(&self.copy_stops);
            let id = params.side_question_id;
            answer.cancel = Some(Box::new(move || {
                lock(&stops).copies.remove(&id);
                stop.cancel();
            }));
        }
        if stop.is_cancelled() {
            return Ok(answer);
        }
        // A stop before the copy's turn is asked for drops the connection, which ends the copy.
        let forked = stop
            .run_until_cancelled(fork_resting_copy(
                establishment,
                resume,
                is_project_untrusted_for(params.purpose),
            ))
            .await;
        let (service, mut copy) = match forked {
            Some(Ok(forked)) => forked,
            Some(Err(error)) => {
                self.remove_copy_stop(params.side_question_id);
                return Err(error);
            }
            None => return Ok(answer),
        };
        // Built before the turn is asked for, so a stop during its start files what it received.
        let tier = copy.declared_tier.clone();
        let mut question = CodexSideQuestion::new(
            service,
            resume.provider_account_id.clone(),
            params,
            (&copy.thread_id, copy.model.clone(), tier),
            stop.clone(),
            answered,
        );
        let mut filing = SessionUsageFiling {
            usage,
            session_id: params.session_id,
            binding_id: params.binding_id.clone(),
            provider_account_id: resume.provider_account_id.clone(),
            pricing: CodexRecorderPricing::new(pricing),
        };
        // Each exported response on the copy's thread is filed where its stream files.
        question.service.dependencies().exports.copy_thread(
            question.service.id(),
            &copy.thread_id,
            &filing,
            &copy.working_directory,
        );
        let switching = &question.service.dependencies().switching;
        let lease = switching.lease_copy_turn(&question.service).await;
        if stop.is_cancelled() {
            return Ok(answer);
        }
        let started = {
            let start = start_turn(
                &copy.connection,
                &copy.thread_id,
                &copy.environment.environment_id,
                &copy.working_directory,
                &copy.skill_pack,
                &params.question,
            );
            tokio::pin!(start);
            tokio::select! {
                biased;
                started = &mut start => started,
                // Once asked for, the turn starts whatever the stop: wait for its id, then stop it.
                () = stop.cancelled() => {
                    stop_detached_turn(&copy.connection, &copy.thread_id, start).await;
                    file_received_usage(
                        &mut copy.frames,
                        &mut question.meter,
                        &mut filing,
                        &question.service,
                        &copy.working_directory,
                    )
                    .await;
                    return Ok(answer);
                }
            }
        };
        let turn_id = match started {
            Ok(turn_id) => turn_id,
            Err(error) => {
                self.remove_copy_stop(params.side_question_id);
                return Err(error);
            }
        };
        question.turn_id = Some(turn_id.clone());
        question.turn_lease = Some(lease);
        self.tasks.spawn(answer_at_rest(
            Arc::clone(&self.dispatch),
            filing,
            question,
            copy,
            turn_id,
            Arc::clone(&self.copy_stops),
        ));
        Ok(answer)
    }
}

/// Forks the resting session's stored conversation that `resume` names into a read-only copy on the
/// account's service, over a connection of its own, the session's folder untrusted where
/// `is_project_untrusted`, with the session's copy environment added for its turn, the copy
/// marked the driver's own there, since no session holds it; the service and the copy. Fails as
/// `ask_at_rest` fails.
pub(crate) async fn fork_resting_copy(
    establishment: &CodexSessionEstablishment,
    resume: &ResumeSessionParams,
    is_project_untrusted: bool,
) -> Result<(Arc<CodexService>, CodexRestingCopy), CodexError> {
    let (service, mut settings) = establishment.compose_resting_conversation(resume).await?;
    settings.level = PermissionLevel::Readonly;
    let (events, frames) = CodexDetachedFrames::new();
    let connection = service.open_detached_connection(events).await?;
    let claim = service.begin_thread_claim();
    // An error from here drops the connection, which ends the copy.
    let hook = copy_message_hook(&service).await?;
    let reply = request_copy_fork(
        &connection,
        hook.as_ref(),
        &settings,
        &resume.resume_handle,
        is_project_untrusted,
    )
    .await?;
    let thread_id = read_copy_thread_id(&service, &resume.resume_handle, &reply)?;
    claim.mark_own(thread_id.clone());
    if let Some(hook) = hook {
        hook.confirm(&connection, &thread_id, &reply).await?;
    }
    let read_only_profile =
        compose_codex_profile_name(PermissionLevel::Readonly, &settings.profile_folders);
    assert_active_permission_profile(&reply, &read_only_profile, THREAD_FORK_METHOD)?;
    let declared_tier = read_codex_declared_tier(resume.session_id, &reply);
    let environment = hold_codex_session_environment(
        &service,
        &connection,
        SessionEnvironment {
            session_id: resume.session_id,
            kind: SessionEnvironmentKind::Copy,
        },
    )
    .await?;
    // Frames stay on the detached connection. The hook command still needs its owner.
    service.register_side_question_thread(thread_id.clone(), resume.session_id);
    Ok((
        Arc::clone(&service),
        CodexRestingCopy {
            service,
            connection,
            frames,
            thread_id,
            skill_pack: settings.skill_pack,
            model: settings.model,
            declared_tier,
            working_directory: settings.working_directory,
            environment,
        },
    ))
}

// Reads a resting session's copy's frames until its turn ended and delivers its answer, each usage
// reading filed through `filing` on the copy's service; once its connection dropped the ask fails
// with no answer, and once the question's stop fired its turn is stopped, the readings received by
// then filed, and nothing is delivered. The copy leaves `copy_stops` and is let go with its
// connection.
async fn answer_at_rest(
    dispatch: Arc<dyn InboundDispatch>,
    mut filing: SessionUsageFiling,
    mut question: CodexSideQuestion,
    mut copy: CodexRestingCopy,
    turn_id: String,
    copy_stops: Arc<Mutex<CodexCopyStops>>,
) {
    let stop = question.stop.clone();
    let read = read_detached_turn(
        &mut copy.frames,
        &mut question.meter,
        &mut filing,
        &question.service,
        &copy.working_directory,
        stop.cancelled(),
    )
    .await;
    lock(&copy_stops).copies.remove(&question.side_question_id);
    if let Some(read) = read {
        question.answer = read.answer;
        deliver_answer(&*dispatch, question, read.turn).await;
    } else {
        stop_detached_turn(&copy.connection, &copy.thread_id, async { Ok(turn_id) }).await;
        file_received_usage(
            &mut copy.frames,
            &mut question.meter,
            &mut filing,
            &question.service,
            &copy.working_directory,
        )
        .await;
    }
}
