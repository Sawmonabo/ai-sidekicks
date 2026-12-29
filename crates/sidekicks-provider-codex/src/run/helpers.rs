//! Native helper runs. An individual interrupt holds the helper at a tool call when hooks are
//! available. Stopping every agent interrupts each helper's turn. The lead can wake it again.

use std::error::Error;
use std::sync::Arc;

use futures::future::{BoxFuture, try_join_all};
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::hook_pauses::PausedRole;
use sidekicks_provider::driver::native_helpers::{
    HelperMessage, HelperRewind, HelperRewindResult, IdleHelperSend, IdleHelperTarget,
    NativeHelpers, PeerToolCheck,
};
use sidekicks_provider::driver::prior_usage::read_prior_emitted;
use sidekicks_provider::driver::run_control::{
    HelperStopOutcome, HelperStopParams, ReattachHelpersParams, ResumeRunOutcome, SteerRank,
    SteerTurnEndedError, WaitingMessage, WithdrawQueuedMessageParams, WithdrawQueuedMessageResult,
};
use sidekicks_provider::outbound_text::OutboundTextOrigin;
use sidekicks_provider::port::agent_tree_lookup::AgentTreeHelper;
use sidekicks_provider::port::usage_sink::UsageSink;
use sidekicks_std::port_registration::PortRegistration;

use crate::DESCRIPTOR;
use crate::app_server_protocol::TURN_INTERRUPT_METHOD;
use crate::hooks::pause::{CodexHookPause, HelperResume};
use crate::intervention::CodexSteerTarget;
use crate::run::control::CodexRunControl;
use crate::run::routes::CodexHelperRoute;
use crate::run::turn_interrupt::{
    CodexRunningTurnInterrupt, CodexTurnInterrupt, interrupt_codex_running_turn,
};
use crate::session::background_terminals::end_codex_turn_commands;
use crate::session::calls::call_codex_session;
use crate::session::detached_conversation::CODEX_DETACHED_INTERRUPT_DEADLINE;
use crate::session::errors::{CodexError, CodexUnansweredCause};
use crate::session::establishment::helpers::CodexReopenedHelper;
use crate::session::inbound::{CodexHelperReopen, CodexSessionCall};
use crate::transport::connection::CodexAppServerConnection;
use crate::turn_evidence::CodexTurnStatus;

use crate::CodexDriver;

// A command cleanup uses the connection and exact turn that answered the stop.
struct HelperCleanup {
    connection: Arc<CodexAppServerConnection>,
    turn_id: String,
}

impl NativeHelpers for CodexDriver {
    fn rewind_helper(
        &self,
        target: HelperRewind,
        apply: bool,
    ) -> BoxFuture<'_, Result<HelperRewindResult, DriverError>> {
        Box::pin(async move {
            let inbound = self.parts()?.slots.require_live(target.session_id)?;
            Ok(
                call_codex_session(&inbound, |reply| CodexSessionCall::RevertHelper {
                    target: Box::new(target),
                    apply,
                    reply,
                })
                .await??,
            )
        })
    }

    fn built_in_tool_label(&self, name: &'static str, effect: &'static str) -> &'static str {
        match name {
            crate::tools::CODEX_COMMAND_TOOL => "Run a command",
            crate::tools::CODEX_PATCH_TOOL => "Apply a patch",
            crate::tools::CODEX_WEB_SEARCH_TOOL => "Web search",
            _ => effect,
        }
    }

    fn peer_tool_check(&self, session: SessionId, agent: AgentId) -> Option<PeerToolCheck> {
        let independent = self.agents.live(agent);
        let views = match &independent {
            Some((owner, parts)) if *owner == session => &parts.views,
            Some(_) => return None,
            None => &self.sessions.views,
        };
        views.peer_tool_check(session, agent)
    }

    fn can_reopen_helper(&self, helper: &AgentTreeHelper) -> bool {
        // Named agents have a path. An unnamed candidate still needs Codex's
        // explicit direct-input permission on its own thread after reattachment.
        helper.provider_path.is_none()
    }

    fn idle_helper(&self, target: IdleHelperTarget) -> BoxFuture<'_, Option<IdleHelperSend>> {
        Box::pin(async move {
            let parts = match target.direct_owner {
                Some(agent) => match self.agents.live(agent) {
                    Some((session, parts)) if session == target.session_id => parts,
                    Some(_) => return None,
                    None => Arc::clone(self.parts().ok()?),
                },
                None => self.run_parts(target.parent).ok()?,
            };
            let inbound = parts.slots.require_live(target.session_id).ok()?;
            loop {
                let selected =
                    call_codex_session(&inbound, |reply| CodexSessionCall::SelectIdleHelper {
                        target: target.clone(),
                        reply,
                    })
                    .await
                    .ok()?;
                match selected {
                    Ok(send) => return send,
                    // No input was submitted. Recheck the same recipient on this actor.
                    Err(landing) => tokio::select! {
                        () = inbound.closed() => return None,
                        () = landing => {}
                    },
                }
            }
        })
    }

    fn has_held_helper(&self, run_id: RunId) -> bool {
        self.run_parts(run_id).is_ok_and(|parts| {
            parts
                .run_control
                .dependencies
                .helper_pauses
                .thread_paused_for(&run_id)
                .is_some()
        })
    }

    fn can_steer_helper(&self, run_id: RunId, origin: OutboundTextOrigin) -> bool {
        self.run_parts(run_id).is_ok_and(|parts| {
            parts.run_routes.helper_route(run_id).is_some_and(|route| {
                route.can_steer_directly()
                    || (origin == OutboundTextOrigin::SystemNarration && route.has_hooks)
            })
        })
    }
}

impl CodexRunControl {
    /// Steer the exact held turn before denying its calls. Helpers without
    /// direct input use their hook. A bare resume releases pending calls.
    pub(crate) async fn send_helper_messages(
        &self,
        run_id: RunId,
        route: CodexHelperRoute,
        messages: Vec<WaitingMessage>,
        rank: SteerRank,
    ) -> Result<ResumeRunOutcome, DriverError> {
        let session_id = route.session_id;
        let routes = &self.dependencies.run_routes;
        let (_control, input) = if !messages.is_empty() && route.can_steer_directly() {
            let control = routes.control_helper(run_id)?;
            let inbound = self.dependencies.slots.require_live(session_id)?;
            self.steer_waiting(
                &inbound,
                CodexSteerTarget::Helper {
                    route: Box::new(route.clone()),
                    pauses: Arc::clone(&self.dependencies.helper_pauses),
                    held: true,
                },
                session_id,
                run_id,
                messages,
            )
            .await?;
            (control, HelperResume::Steered)
        } else {
            if messages
                .iter()
                .any(|message| message.origin == OutboundTextOrigin::HumanText)
            {
                return Err(SteerTurnEndedError { run_id }.into());
            }
            let waiting = try_join_all(messages.into_iter().map(|message| {
                HelperMessage::resolve(&*self.dependencies.attachments, &session_id, message)
            }))
            .await?;
            (
                routes.control_helper(run_id)?,
                HelperResume::Hook(waiting, rank),
            )
        };
        if !routes.controls_helper(run_id, &route) {
            return Err(SteerTurnEndedError { run_id }.into());
        }
        let ended = self.dependencies.helper_pauses.resume(
            &route.thread_id,
            &CodexHookPause::helper(session_id, run_id),
            input,
        )?;
        self.dependencies
            .run_routes
            .end_helper_interrupt(run_id, &route);
        Ok(ResumeRunOutcome {
            is_hold_lost: ended.had_lost_hold,
        })
    }

    /// Only a helper's unsent hook messages can be withdrawn. Lead steers go directly to Codex.
    pub(crate) fn withdraw_message(
        &self,
        params: &WithdrawQueuedMessageParams,
    ) -> WithdrawQueuedMessageResult {
        if self
            .dependencies
            .helper_pauses
            .withdraw(params.run_id, &params.client_idempotency_key)
        {
            WithdrawQueuedMessageResult::Withdrawn {}
        } else {
            WithdrawQueuedMessageResult::AlreadyDelivered {}
        }
    }

    /// Hold a helper at a hook until its next message. With no hooks, require
    /// confirmation that Codex interrupted its own turn.
    pub(crate) async fn hold_interrupted_helper(
        &self,
        run_id: RunId,
        route: &CodexHelperRoute,
    ) -> Result<(), DriverError> {
        if !route.has_hooks {
            if self.stop_bound_helper(run_id, route).await? == HelperStopOutcome::AlreadyEnded {
                return Err(SteerTurnEndedError { run_id }.into());
            }
            return Ok(());
        }
        let Some((connection, hook_target)) = self
            .helper_connection(route.session_id, Some(&route.thread_id))
            .await?
        else {
            return Err(SteerTurnEndedError { run_id }.into());
        };
        let routes = &self.dependencies.run_routes;
        let control = routes.control_helper(run_id)?;
        let Some(previous) = routes.begin_helper_interrupt(run_id, route) else {
            return Err(SteerTurnEndedError { run_id }.into());
        };
        if previous.is_interrupted_by_daemon {
            return if self
                .dependencies
                .helper_pauses
                .thread_paused_for(&run_id)
                .is_some()
            {
                Ok(())
            } else {
                Err(SteerTurnEndedError { run_id }.into())
            };
        }
        if let Err(ended) = self.dependencies.helper_pauses.pause(
            &route.thread_id,
            PausedRole::Helper,
            CodexHookPause::helper(route.session_id, run_id),
            true,
        ) {
            routes.end_helper_interrupt(run_id, route);
            return Err(ended.into());
        }
        drop(control);
        if let Some(turn) = previous.turn_id.as_deref() {
            end_codex_turn_commands(&connection, &previous.thread_id, turn).await;
        }
        if let Some(hook) = hook_target {
            hook.notify("Interrupt", serde_json::json!({"reason":"user"}));
        }
        Ok(())
    }

    /// Interrupts a helper's running turn on its own conversation and ends the commands it left
    /// running; the route is marked first, so the helper's end reads as this interrupt's however
    /// soon it arrives, and cleared unless Codex stopped a running turn, so any other end reads as
    /// the helper's own. A run with no helper route answers at once with nothing sent. Answers no
    /// steers, since a helper holds none of the queue's; fails as the helper's stop fails.
    pub(super) async fn interrupt_helper_run(
        &self,
        run_id: RunId,
    ) -> Result<Vec<QueueItemId>, CodexError> {
        let Some(route) = self.dependencies.run_routes.helper_route(run_id) else {
            return Ok(Vec::new());
        };
        self.stop_bound_helper(run_id, &route).await?;
        Ok(Vec::new())
    }

    /// Stops the helper `params.subagent_id` names from the console, its lead going on: its running
    /// turn is interrupted, which Codex can continue, and its commands ended.
    /// A bound route is marked first, as an interrupt marks it,
    /// and cleared unless Codex stopped a running turn. A stop denies parked calls once the
    /// interrupt is sent. Fails as a request fails, and with
    /// `CodexError::Unanswered` past [`CODEX_DETACHED_INTERRUPT_DEADLINE`].
    pub(crate) async fn stop_child_run(
        &self,
        params: &HelperStopParams,
    ) -> Result<HelperStopOutcome, CodexError> {
        let Some(route) = self.dependencies.run_routes.helper_route(params.run_id) else {
            return Ok(HelperStopOutcome::AlreadyEnded);
        };
        if route.session_id != params.session_id || route.thread_id != params.subagent_id.as_str() {
            return Ok(HelperStopOutcome::AlreadyEnded);
        }
        self.stop_bound_helper(params.run_id, &route).await
    }

    /// The connection of the session's live conversation, reached as run control reaches it;
    /// `None` for a session not live (asleep, closing or starting again). Fails as the session's
    /// reading fails or its service has no connection.
    pub(crate) async fn live_connection(
        &self,
        session_id: SessionId,
    ) -> Result<Option<Arc<CodexAppServerConnection>>, CodexError> {
        Ok(self
            .helper_connection(session_id, None)
            .await?
            .map(|(connection, _)| connection))
    }

    async fn helper_connection(
        &self,
        session_id: SessionId,
        thread_id: Option<&str>,
    ) -> Result<
        Option<(
            Arc<CodexAppServerConnection>,
            Option<crate::hooks::agents::AgentHookTarget>,
        )>,
        CodexError,
    > {
        let Ok(inbound) = self.dependencies.slots.require_live(session_id) else {
            return Ok(None);
        };
        let reading = call_codex_session(&inbound, |reply| CodexSessionCall::ReadSession {
            thread_id: thread_id.map(str::to_owned),
            reply,
        })
        .await?;
        Ok(Some((reading.connection?, reading.hook_target)))
    }

    /// Reopens each of `params.helpers` that holds no helper route, in the order given, parents
    /// first, ancestors included, since Codex reopens a helper only once its parent is loaded: a
    /// helper an adoption reopened holds a route. Each is registered on the session's service
    /// first, so its frames reach the session. One whose own run was live is then bound to that
    /// run and registered in the session's routing, its usage based on what `usage` reads was
    /// already metered on it; an ancestor reopened only so its descendants load binds no run, so
    /// nothing reaches its ended run. Reopening an unloaded helper loads it, which has Codex
    /// record the turn the restart cut as interrupted. A refused reopen, or a restore the
    /// session's task did not take, is logged and the rest go on. Then the move of each helper the
    /// store holds in the background is restored: ended where its parent already waits, else
    /// remembered for the parent's next wait. Fails only for a session not live or a service not
    /// running.
    pub(crate) async fn reattach_helpers(
        &self,
        params: &ReattachHelpersParams,
        usage: &PortRegistration<Arc<dyn UsageSink>>,
    ) -> Result<(), CodexError> {
        let inbound = self.dependencies.slots.require_live(params.session_id)?;
        let reading = call_codex_session(&inbound, |reply| CodexSessionCall::ReadSession {
            thread_id: None,
            reply,
        })
        .await?;
        reading.connection?;
        for helper in &params.helpers {
            if self.dependencies.run_routes.has_helper_route(helper.run_id) {
                continue;
            }
            // A Codex helper's id is its own conversation's.
            let thread_id = helper.subagent_id.as_str();
            let reopened = call_codex_session(&inbound, |reply| CodexSessionCall::ReopenThread {
                thread_id: thread_id.to_owned(),
                source: CodexHelperReopen::Restored {
                    role: helper.role.clone(),
                },
                reply,
            })
            .await?;
            let mut reopened = match reopened {
                Ok(reply) => CodexReopenedHelper::of_reply(&reply),
                Err(error) => {
                    tracing::warn!(
                        session_id = %params.session_id,
                        run_id = %helper.run_id,
                        thread_id = %thread_id,
                        error = &error as &(dyn Error + 'static),
                        "codex refused the reopen of a helper after a restart"
                    );
                    continue;
                }
            };
            if !helper.was_live {
                continue;
            }
            let prior_emitted = read_prior_emitted(
                usage,
                DESCRIPTOR.provider_id(),
                params.session_id,
                thread_id,
            )
            .await;
            // The reopen names the model the helper runs on now, else its node names its first.
            reopened.model = reopened.model.or_else(|| {
                helper
                    .model_id
                    .as_ref()
                    .map(|model| model.as_str().to_owned())
            });
            let restored = call_codex_session(&inbound, |reply| CodexSessionCall::RestoreHelper {
                helper: Box::new(helper.clone()),
                prior_emitted,
                reopened: Box::new(reopened),
                reply,
            })
            .await;
            if let Err(error) = restored {
                tracing::warn!(
                    session_id = %params.session_id,
                    run_id = %helper.run_id,
                    thread_id = %thread_id,
                    error = &error as &(dyn Error + 'static),
                    "a helper reopened after a restart was not restored on its session"
                );
            }
        }
        let moved_helper_thread_ids = params
            .helpers
            .iter()
            .filter(|helper| helper.was_live && helper.is_in_background)
            .map(|helper| helper.subagent_id.as_str().to_owned())
            .collect();
        call_codex_session(&inbound, |reply| CodexSessionCall::RestoreHelperMoves {
            moved_helper_thread_ids,
            reply,
        })
        .await?;
        Ok(())
    }

    // Mark only the binding the person saw. A failed stop leaves a prior hold intact.
    async fn stop_bound_helper(
        &self,
        run_id: RunId,
        route: &CodexHelperRoute,
    ) -> Result<HelperStopOutcome, CodexError> {
        let routes = &self.dependencies.run_routes;
        let control = routes.control_helper(run_id)?;
        let Some(previous) = routes.begin_helper_interrupt(run_id, route) else {
            return Ok(HelperStopOutcome::AlreadyEnded);
        };
        let stopped = self
            .stop_helper_turn(run_id, &previous, !previous.is_interrupted_by_daemon)
            .await;
        if matches!(&stopped, Ok((HelperStopOutcome::Interrupted, _))) {
            self.dependencies.helper_pauses.interrupt_sent(
                route.session_id,
                &route.thread_id,
                run_id,
            );
        } else if !previous.is_interrupted_by_daemon {
            routes.end_helper_interrupt(run_id, &previous);
        }
        drop(control);
        let (answer, cleanup) = stopped?;
        // The provider already answered. A slow cleanup cannot undo the stop or
        // touch a command owned by a different turn, even if the route retired.
        if let Some(cleanup) = cleanup {
            end_codex_turn_commands(&cleanup.connection, &route.thread_id, &cleanup.turn_id).await;
        }
        Ok(answer)
    }

    // Stop only the original turn, within the interrupt deadline. Return its
    // connection for cleanup after a confirmed stop or a completed or failed turn.
    async fn stop_helper_turn(
        &self,
        run_id: RunId,
        route: &CodexHelperRoute,
        should_notify: bool,
    ) -> Result<(HelperStopOutcome, Option<HelperCleanup>), CodexError> {
        let session_id = route.session_id;
        let thread_id = route.thread_id.as_str();
        let current = || self.dependencies.run_routes.controls_helper(run_id, route);
        tokio::time::timeout(CODEX_DETACHED_INTERRUPT_DEADLINE, async {
            // Its helpers end with the session, as Claude Code's end with its process.
            let Some((connection, hook_target)) =
                self.helper_connection(session_id, Some(thread_id)).await?
            else {
                return Ok((HelperStopOutcome::AlreadyEnded, None));
            };
            let interrupt = interrupt_codex_running_turn(&connection, thread_id, |newest| {
                self.dependencies
                    .run_routes
                    .controls_helper_turn(run_id, route, newest)
            })
            .await;
            let (stopped, turn_id) = match (interrupt, route.turn_id.as_ref()) {
                (Ok(CodexRunningTurnInterrupt::Running(answer, turn)), _) => {
                    let outcome = match answer {
                        CodexTurnInterrupt::Stopped => HelperStopOutcome::Interrupted,
                        CodexTurnInterrupt::AlreadyEnded => HelperStopOutcome::AlreadyEnded,
                    };
                    (outcome, turn)
                }
                (Ok(CodexRunningTurnInterrupt::NoTurn), _) if !current() => {
                    return Ok((HelperStopOutcome::AlreadyEnded, None));
                }
                (
                    Ok(CodexRunningTurnInterrupt::Untouched(Some(CodexTurnStatus::Interrupted))),
                    Some(_),
                ) => {
                    return Ok((HelperStopOutcome::AlreadyInterrupted, None));
                }
                (
                    Ok(CodexRunningTurnInterrupt::Untouched(Some(
                        CodexTurnStatus::Completed | CodexTurnStatus::Failed,
                    ))),
                    Some(turn),
                ) => (HelperStopOutcome::AlreadyEnded, turn.clone()),
                (
                    Ok(CodexRunningTurnInterrupt::NoTurn | CodexRunningTurnInterrupt::Untouched(_)),
                    _,
                ) => {
                    return Err(CodexError::Transport {
                        detail: "The helper's current turn could not be confirmed.".to_owned(),
                        cause: None,
                    });
                }
                (Err(error), _) if error.is_thread_not_found() => {
                    // Codex no longer holds the helper, so its session lets it go whole; a
                    // session that ended meanwhile let it go with everything else.
                    if current()
                        && let Ok(inbound) = self.dependencies.slots.require_live(session_id)
                        && let Err(error) =
                            call_codex_session(&inbound, |reply| CodexSessionCall::LetGoHelper {
                                helper_thread_id: thread_id.to_owned(),
                                reply,
                            })
                            .await
                    {
                        tracing::debug!(
                            %session_id,
                            thread_id,
                            error = &error as &(dyn Error + 'static),
                            "a helper codex no longer holds went with its ended session"
                        );
                    }
                    return Ok((HelperStopOutcome::AlreadyEnded, None));
                }
                (Err(error), _) => return Err(error),
            };
            if should_notify
                && matches!(stopped, HelperStopOutcome::Interrupted)
                && let Some(hook) = hook_target
            {
                hook.notify("Interrupt", serde_json::json!({"reason":"user"}));
            }
            Ok((
                stopped,
                Some(HelperCleanup {
                    connection,
                    turn_id,
                }),
            ))
        })
        .await
        .unwrap_or_else(|_elapsed| {
            Err(CodexError::Unanswered {
                method: TURN_INTERRUPT_METHOD.to_owned(),
                cause: CodexUnansweredCause::Deadline {
                    timeout: CODEX_DETACHED_INTERRUPT_DEADLINE,
                },
            })
        })
    }
}

#[cfg(test)]
mod tests {
    //! A Codex helper's stop and its re-attach after a restart against the scripted service, on
    //! paused time, so the stop's deadline is passed by moving the clock rather than by a real
    //! wait.

    use std::sync::Arc;
    use std::time::Duration;

    use rstest::rstest;
    use serde_json::json;
    use sidekicks_contracts::run::id::RunId;
    use sidekicks_contracts::run::subagent::SubagentId;
    use sidekicks_provider::driver::run_control::{HelperStopOutcome, HelperStopParams};
    use sidekicks_provider::driver::test_registry::{new_run_id, new_session_id};

    use crate::session::detached_conversation::CODEX_DETACHED_INTERRUPT_DEADLINE;
    use crate::session::errors::{CodexError, CodexUnansweredCause};
    use crate::session::test_fixture::TestCodexSession;

    /// The helper's own conversation, which is its id.
    const HELPER_THREAD: &str = "helper-thread";

    /// The helper's newest turn.
    const HELPER_TURN: &str = "helper-turn";

    /// Past the stop's own deadline, so a stop with none fails the test rather than hanging it.
    const DEADLOCK_BOUND: Duration = Duration::from_secs(60);

    // How the scripted service answers the stop's requests.
    #[derive(Clone, Copy)]
    enum ServiceAnswer {
        // Lists the newest turn with this status; a running one's interrupt is answered `{}`, and
        // the commands of any but an interrupted one are listed as none.
        Newest(&'static str),
        // Refuses the turn list with `-32600` and these words.
        ListRefused(&'static str),
        // Lists a running turn and refuses its interrupt with this code and these words; after
        // Codex's `-32600` that the turn already ended, the commands are listed as none.
        InterruptRefused(i64, &'static str),
        // Reads the turn list and never answers it.
        Silent,
        // Is asked nothing: the stop names a session with no live conversation.
        NotLive,
    }

    // What the stop answers.
    #[derive(Clone, Copy, Debug)]
    enum StopAnswer {
        Outcome(HelperStopOutcome),
        Refused,
        PastDeadline,
    }

    // Which of the two helper stops a test takes.
    #[derive(Clone, Copy, Debug)]
    enum HelperStop {
        // The person's interrupt of the helper's run.
        Interrupt,
        // The stop from the console.
        Stop,
    }

    // A helper's stop, by the person's interrupt of its run or from the console, reads its newest
    // turn on its own conversation alone: a running one is interrupted and its commands ended, an
    // interrupted one is left so, and an ended one, a helper no message reached, a conversation
    // Codex does not hold, an interrupt racing the turn's own end and a session not live all read
    // as ended, the commands of an ended turn ended again; a refused interrupt and a service that
    // never answers fail. The route keeps the daemon's interrupt mark only where Codex stopped a
    // running turn, so any other end reads as the helper's own. Kills: the status not read (the
    // interrupted case), a conversation Codex does not hold read as a failure (the missing
    // thread case), a session not live read as a failure (the not-live case), no deadline (the
    // silent case outlives the test's bound), the commands not ended after an interrupt or on an
    // ended turn (the commands list never comes in the running, completed and turn-ended-first
    // cases), the mark never set (the running case), the mark kept on any other answer or a failure
    // (every other case), and anything sent to the lead's conversation (something more is sent).
    #[rstest]
    #[case::stop_running(
        ServiceAnswer::Newest("inProgress"),
        StopAnswer::Outcome(HelperStopOutcome::Interrupted),
        HelperStop::Stop
    )]
    #[case::interrupt_running(
        ServiceAnswer::Newest("inProgress"),
        StopAnswer::Outcome(HelperStopOutcome::Interrupted),
        HelperStop::Interrupt
    )]
    #[case::interrupted(
        ServiceAnswer::Newest("interrupted"),
        StopAnswer::Outcome(HelperStopOutcome::AlreadyInterrupted),
        HelperStop::Stop
    )]
    #[case::completed(
        ServiceAnswer::Newest("completed"),
        StopAnswer::Outcome(HelperStopOutcome::AlreadyEnded),
        HelperStop::Stop
    )]
    #[case::thread_not_found(
        ServiceAnswer::ListRefused("thread not found: helper-thread"),
        StopAnswer::Outcome(HelperStopOutcome::AlreadyEnded),
        HelperStop::Stop
    )]
    #[case::turn_ended_first(
        ServiceAnswer::InterruptRefused(-32600, "no active turn to interrupt"),
        StopAnswer::Outcome(HelperStopOutcome::AlreadyEnded),
        HelperStop::Stop
    )]
    #[case::interrupt_failed(
        ServiceAnswer::InterruptRefused(-32603, "internal error"),
        StopAnswer::Refused,
        HelperStop::Stop
    )]
    #[case::silent(ServiceAnswer::Silent, StopAnswer::PastDeadline, HelperStop::Stop)]
    #[case::not_live(
        ServiceAnswer::NotLive,
        StopAnswer::Outcome(HelperStopOutcome::AlreadyEnded),
        HelperStop::Stop
    )]
    #[tokio::test(start_paused = true)]
    async fn a_helpers_stop_answers_from_its_newest_turn(
        #[case] service: ServiceAnswer,
        #[case] expected: StopAnswer,
        #[case] helper_stop_kind: HelperStop,
    ) {
        let mut session = TestCodexSession::start().await;
        let helper_run = new_run_id();
        let mut params = helper_stop(&session, helper_run);
        if matches!(service, ServiceAnswer::NotLive) {
            params.session_id = new_session_id();
        }
        let run_routes = Arc::clone(&session.task.run_routes);
        let admission = crate::delivery::memory::HelperAdmission::new(helper_run);
        run_routes.bind_helper_run(
            helper_run,
            crate::run::routes::CodexHelperRoute {
                multi_agent_version:
                    crate::service::supervisor::routing::CodexMultiAgentVersion::V1,
                mcp_generation: None,
                approval_policy: crate::permission_level::CodexApprovalPolicy::OnRequest,
                session_id: params.session_id,
                role: None,
                admission: Some(admission.lifetime()),
                turn_id: Some(HELPER_TURN.to_owned()),
                thread_id: HELPER_THREAD.to_owned(),
                binding_id: session.record_binding().await,
                provider_account_id: session.task.record.provider_account_id.clone(),
                tools: None,
                has_hooks: false,
                is_interrupted_by_daemon: false,
            },
        );
        let control = Arc::clone(&session.task.run_control);
        let task = &mut session.task;
        let script = &mut session.scripted.script;
        let service_side = async {
            if matches!(service, ServiceAnswer::NotLive) {
                return;
            }
            let listed = script.next_sent().await;
            assert_eq!(listed["method"], "thread/turns/list");
            assert_eq!(listed["params"]["threadId"], HELPER_THREAD);
            assert_eq!(listed["params"]["limit"], 1);
            let (status, interrupt_refusal) = match service {
                ServiceAnswer::Silent => {
                    // Moved past the deadline here rather than left to auto-advance, which a
                    // blocking task in flight would hold back.
                    tokio::time::advance(CODEX_DETACHED_INTERRUPT_DEADLINE).await;
                    return;
                }
                ServiceAnswer::ListRefused(message) => {
                    script.send(&json!({
                        "jsonrpc": "2.0",
                        "id": listed["id"],
                        "error": {"code": -32600, "message": message},
                    }));
                    return;
                }
                ServiceAnswer::NotLive => return,
                ServiceAnswer::Newest(status) => (status, None),
                ServiceAnswer::InterruptRefused(code, message) => {
                    ("inProgress", Some((code, message)))
                }
            };
            script.answer(
                &listed,
                &json!({"data": [{"id": HELPER_TURN, "status": status}]}),
            );
            if status == "interrupted" {
                return;
            }
            if status == "inProgress" {
                let interrupt = script.next_sent().await;
                assert_eq!(interrupt["method"], "turn/interrupt");
                assert_eq!(
                    interrupt["params"],
                    json!({"threadId": HELPER_THREAD, "turnId": HELPER_TURN})
                );
                match interrupt_refusal {
                    Some((code, message)) => {
                        script.send(&json!({
                            "jsonrpc": "2.0",
                            "id": interrupt["id"],
                            "error": {"code": code, "message": message},
                        }));
                        if code != -32600 {
                            return;
                        }
                    }
                    None => script.answer(&interrupt, &json!({})),
                }
            }
            let commands = script.next_sent().await;
            assert_eq!(commands["method"], "thread/backgroundTerminals/list");
            assert_eq!(commands["params"]["threadId"], HELPER_THREAD);
            script.answer(&commands, &json!({"data": []}));
        };
        let stopping = async {
            match helper_stop_kind {
                // An interrupt answers no steers, and takes the outcome only as its mark.
                HelperStop::Interrupt => control.interrupt_run(helper_run).await.map(|steers| {
                    assert_eq!(steers, Vec::new());
                    None
                }),
                HelperStop::Stop => control.stop_child_run(&params).await.map(Some),
            }
        };
        let (stopped, ()) = tokio::time::timeout(
            DEADLOCK_BOUND,
            Box::pin(async { tokio::join!(task.drive(stopping), service_side) }),
        )
        .await
        .expect("the helper's stop is answered within its deadline");

        let route = run_routes
            .retire_helper_run(helper_run)
            .expect("the helper's route stays until its end");
        assert_eq!(
            route.is_interrupted_by_daemon,
            matches!(
                expected,
                StopAnswer::Outcome(HelperStopOutcome::Interrupted)
            ),
            "the mark stands only for a turn Codex stopped"
        );
        match expected {
            StopAnswer::Outcome(outcome) => {
                let answered = stopped.expect("the helper's stop is answered");
                if matches!(helper_stop_kind, HelperStop::Stop) {
                    assert_eq!(answered, Some(outcome));
                }
            }
            StopAnswer::Refused => assert!(
                matches!(
                    stopped,
                    Err(CodexError::ProviderRequest { code: -32603, .. })
                ),
                "{stopped:?}"
            ),
            StopAnswer::PastDeadline => assert!(
                matches!(
                    stopped,
                    Err(CodexError::Unanswered {
                        cause: CodexUnansweredCause::Deadline { timeout },
                        ..
                    }) if timeout == CODEX_DETACHED_INTERRUPT_DEADLINE
                ),
                "{stopped:?}"
            ),
        }
        assert!(
            session.scripted.script.sent.try_recv().is_err(),
            "nothing more was sent"
        );
    }

    // The stop of the helper on `HELPER_THREAD` in `session`, whose own run is `run_id`.
    fn helper_stop(session: &TestCodexSession, run_id: RunId) -> HelperStopParams {
        HelperStopParams {
            session_id: session.task.record.session_id,
            run_id,
            subagent_id: SubagentId::new(HELPER_THREAD.to_owned()).expect("a helper id"),
        }
    }
}
