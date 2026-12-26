//! A Codex helper stopped alone, at its token limit or refused by the daemon after it started: its
//! own conversation's running turn is interrupted, so the lead's turn, on its own conversation,
//! goes on; each turn it starts after is interrupted at its start, and each of its pre-tool calls
//! is denied with the sentence its stop's reason carries, which the helper reads. A stop at its
//! token limit or its setup lasts until a later message opens a new own run of the helper.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use futures::future::BoxFuture;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::run_control::{HelperStopParams, HelperStopReason};
use sidekicks_std::mutex_lock::lock;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::hooks::server::{CodexHookAnswer, CodexHookAnswerer, CodexHookEvent, CodexHookInput};
use crate::lifecycle::CodexDriver;
use crate::run::turn_interrupt::{interrupt_codex_running_turn, interrupt_codex_turn};
use crate::session::errors::CodexError;
use crate::session::state::CodexSessionRecord;

/// The helper conversations stopped alone, whose every later turn is interrupted at its start and
/// whose every pre-tool call is denied.
pub(crate) struct CodexStoppedHelpers {
    // Each stopped helper by its own conversation's id, which no other conversation shares.
    helpers: Mutex<HashMap<String, StoppedHelper>>,
    // The driver's tasks, which each interrupt runs on.
    tasks: TaskTracker,
}

// A stopped helper's session and why it was stopped.
struct StoppedHelper {
    session_id: SessionId,
    run_id: RunId,
    reason: HelperStopReason,
}

impl CodexStoppedHelpers {
    /// No helper stopped yet, each interrupt run on `tasks`, the driver's.
    pub(crate) fn new(tasks: TaskTracker) -> Self {
        Self {
            helpers: Mutex::default(),
            tasks,
        }
    }

    /// Marks the helper conversation `helper_thread_id` of `session_id` stopped for `reason`; a
    /// later stop's reason replaces an earlier one, but never the person's stop of every agent.
    pub(crate) fn stop(
        &self,
        session_id: SessionId,
        helper_thread_id: &str,
        run_id: RunId,
        reason: HelperStopReason,
    ) {
        let mut helpers = lock(&self.helpers);
        if helpers
            .get(helper_thread_id)
            .is_some_and(|stopped| matches!(stopped.reason, HelperStopReason::StopAll))
        {
            return;
        }
        helpers.insert(
            helper_thread_id.to_owned(),
            StoppedHelper {
                session_id,
                run_id,
                reason,
            },
        );
    }

    /// Stops the helper conversation `helper_thread_id` of the session `record` holds for
    /// `reason`, as [`Self::stop`] does, and interrupts the turn it is running; the interrupt runs
    /// on a task of the driver's, since the frame that asks for it is still being delivered, and a
    /// failed one is logged.
    pub(crate) fn stop_running(
        &self,
        record: &CodexSessionRecord,
        helper_thread_id: &str,
        run_id: RunId,
        reason: HelperStopReason,
    ) {
        self.stop(record.session_id, helper_thread_id, run_id, reason);
        let service = Arc::clone(&record.service);
        let session_id = record.session_id;
        let helper_thread_id = helper_thread_id.to_owned();
        self.tasks.spawn(async move {
            let stopped = match service.connection() {
                Ok(connection) => {
                    interrupt_codex_running_turn(&connection, &helper_thread_id, None)
                        .await
                        .map(drop)
                }
                Err(error) => Err(error),
            };
            if let Err(error) = stopped {
                tracing::warn!(
                    error = &error as &(dyn std::error::Error + 'static),
                    %session_id,
                    helper_thread_id,
                    "a stopped codex helper's running turn could not be interrupted"
                );
            }
        });
    }

    /// Interrupts the turn `turn_id` that the helper conversation `helper_thread_id` of the
    /// session `record` holds just started, when that helper was stopped; the interrupt runs on a
    /// task of the driver's, and a failed one is logged.
    pub(crate) fn interrupt_started_turn(
        &self,
        record: &CodexSessionRecord,
        helper_thread_id: &str,
        turn_id: &str,
    ) {
        let is_stopped = lock(&self.helpers).contains_key(helper_thread_id);
        if !is_stopped {
            return;
        }
        let service = Arc::clone(&record.service);
        let session_id = record.session_id;
        let helper_thread_id = helper_thread_id.to_owned();
        let turn_id = turn_id.to_owned();
        self.tasks.spawn(async move {
            let interrupted = match service.connection() {
                Ok(connection) => interrupt_codex_turn(&connection, &helper_thread_id, &turn_id)
                    .await
                    .map(drop),
                Err(error) => Err(error),
            };
            if let Err(error) = interrupted {
                tracing::warn!(
                    error = &error as &(dyn std::error::Error + 'static),
                    %session_id,
                    helper_thread_id,
                    turn_id,
                    "a stopped codex helper could not be interrupted at its turn's start"
                );
            }
        });
    }

    /// Clears the stop the last own run of the helper conversation `helper_thread_id` took, at its
    /// token limit or refused at its setup, as its next own run starts, so that run's turns go
    /// through; the person's stop of every agent stays.
    pub(crate) fn release(&self, helper_thread_id: &str) {
        let mut helpers = lock(&self.helpers);
        if helpers
            .get(helper_thread_id)
            .is_some_and(|stopped| !matches!(stopped.reason, HelperStopReason::StopAll))
        {
            helpers.remove(helper_thread_id);
        }
    }

    /// Whether the helper conversation `helper_thread_id` was stopped with every agent, a stop no
    /// later run clears.
    pub(crate) fn is_stopped_with_every_agent(&self, helper_thread_id: &str) -> bool {
        lock(&self.helpers)
            .get(helper_thread_id)
            .is_some_and(|stopped| matches!(stopped.reason, HelperStopReason::StopAll))
    }

    /// Lets go of the stop of a helper conversation Codex no longer holds.
    pub(crate) fn forget_helper(&self, helper_thread_id: &str) {
        lock(&self.helpers).remove(helper_thread_id);
    }

    /// Lets go of a closed session's stopped helpers.
    pub(crate) fn forget_session(&self, session_id: SessionId) {
        lock(&self.helpers).retain(|_, stopped| stopped.session_id != session_id);
    }

    /// Whether the helper conversation `helper_thread_id` was stopped at its token limit.
    pub(crate) fn is_stopped_at_token_limit(&self, helper_thread_id: &str) -> bool {
        lock(&self.helpers)
            .get(helper_thread_id)
            .is_some_and(|stopped| matches!(stopped.reason, HelperStopReason::TokenLimit))
    }
}

impl CodexDriver {
    /// Stops the helper `params.subagent_id` names, whose id is its own conversation's, by
    /// interrupting that conversation's running turn, and marks it so each turn it starts later is
    /// interrupted at its start; a session not live, reached as run control reaches it, or a helper
    /// running no turn is left as it is. Fails as the session's reading and the service's requests
    /// do.
    pub(crate) async fn stop_helper_at_token_limit(
        &self,
        params: HelperStopParams,
    ) -> Result<(), DriverError> {
        let parts = self.run_parts(params.run_id)?;
        parts.stopped_helpers.stop(
            params.session_id,
            params.subagent_id.as_str(),
            params.run_id,
            HelperStopReason::TokenLimit,
        );
        let Some(connection) = parts.run_control.live_connection(params.session_id).await? else {
            return Ok(());
        };
        interrupt_codex_running_turn(&connection, params.subagent_id.as_str(), None).await?;
        Ok(())
    }
}

impl CodexHookAnswerer for CodexStoppedHelpers {
    fn pre_tool_denial(
        &self,
        input: &CodexHookInput,
        refused_run: Option<RunId>,
    ) -> Option<String> {
        lock(&self.helpers)
            .get(&input.thread_id)
            .filter(|stopped| {
                stopped.session_id == input.owner.session_id
                    && refused_run.is_none_or(|id| stopped.run_id == id)
            })
            .map(|stopped| stopped.reason.sentence())
    }

    /// Denies a stopped helper's pre-tool call with its stop's sentence; any other call is left to
    /// the next answerer. Never fails.
    fn answer<'a>(
        &'a self,
        input: &'a CodexHookInput,
        _token: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<Option<CodexHookAnswer>, CodexError>> {
        let answer = match input.event {
            CodexHookEvent::PreToolUse => self
                .pre_tool_denial(input, None)
                .map(|reason| CodexHookAnswer::Deny { reason }),
            CodexHookEvent::PostToolUse => None,
        };
        Box::pin(std::future::ready(Ok(answer)))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rstest::rstest;
    use serde_json::{Map, Value};
    use sidekicks_provider::driver::run_control::HelperStopReason;
    use sidekicks_provider::driver::test_registry::{new_run_id, new_session_id};
    use sidekicks_provider::run::delivery::RunSetupRefusal;
    use tokio_util::sync::CancellationToken;
    use tokio_util::task::TaskTracker;

    use super::CodexStoppedHelpers;
    use crate::hooks::server::{
        CodexHookAnswer, CodexHookCall, CodexHookDispatch, CodexHookEvent, CodexHookOwner,
    };

    /// The helper's own conversation, which is its id.
    const HELPER_THREAD: &str = "helper-thread";

    /// The lead's own conversation.
    const LEAD_THREAD: &str = "lead-thread";

    // A stopped helper's every pre-tool call is denied with its stop's sentence, which names the
    // session's level only for a posture rejection, while the lead's calls and the helper's
    // post-tool calls pass, and a forgotten session's helper passes again. Killed by a stop that
    // keeps no reason, by an answer keyed off another conversation, and by a setup refusal worded
    // as a level that cannot run.
    #[rstest]
    #[case::token_limit(HelperStopReason::TokenLimit, false)]
    #[case::posture_refused(setup_refused(true), true)]
    #[case::setup_refused(setup_refused(false), false)]
    #[tokio::test]
    async fn a_stopped_helpers_tool_calls_are_denied_with_its_reason(
        #[case] reason: HelperStopReason,
        #[case] names_the_level: bool,
    ) {
        let stopped = Arc::new(CodexStoppedHelpers::new(TaskTracker::new()));
        let session_id = new_session_id();
        let sentence = reason.sentence();
        stopped.stop(session_id, HELPER_THREAD, new_run_id(), reason);

        let denied = Some(CodexHookAnswer::Deny {
            reason: sentence.clone(),
        });
        for _ in 0..2 {
            assert_eq!(
                hook_call(
                    &stopped,
                    session_id,
                    CodexHookEvent::PreToolUse,
                    HELPER_THREAD
                )
                .await,
                denied
            );
        }
        assert_eq!(sentence.contains("permission level"), names_the_level);
        assert_eq!(
            hook_call(
                &stopped,
                session_id,
                CodexHookEvent::PreToolUse,
                LEAD_THREAD
            )
            .await,
            Some(CodexHookAnswer::Pass)
        );
        assert_eq!(
            hook_call(
                &stopped,
                session_id,
                CodexHookEvent::PostToolUse,
                HELPER_THREAD
            )
            .await,
            Some(CodexHookAnswer::Pass)
        );
        stopped.forget_session(session_id);
        assert_eq!(
            hook_call(
                &stopped,
                session_id,
                CodexHookEvent::PreToolUse,
                HELPER_THREAD
            )
            .await,
            Some(CodexHookAnswer::Pass)
        );
    }

    // A release clears the stop a helper's last own run took, at its token limit or its setup,
    // and the person's stop of every agent is neither released nor replaced by a later stop.
    // Kills: a setup refusal outliving its run; a `StopAll` stop released, or overwritten by a
    // token-limit stop and then released.
    #[rstest]
    #[case::token_limit(HelperStopReason::TokenLimit, true)]
    #[case::setup_refused(setup_refused(false), true)]
    #[case::stop_all(HelperStopReason::StopAll, false)]
    #[tokio::test]
    async fn a_release_clears_only_a_stop_of_the_helpers_last_run(
        #[case] reason: HelperStopReason,
        #[case] is_released: bool,
    ) {
        let stopped = Arc::new(CodexStoppedHelpers::new(TaskTracker::new()));
        let session_id = new_session_id();
        let sentence = reason.sentence();
        let run_id = new_run_id();
        stopped.stop(session_id, HELPER_THREAD, run_id, reason);
        if !is_released {
            // A token-limit stop after the person's stop of every agent leaves it in place.
            stopped.stop(
                session_id,
                HELPER_THREAD,
                run_id,
                HelperStopReason::TokenLimit,
            );
        }

        stopped.release(HELPER_THREAD);

        let expected = if is_released {
            CodexHookAnswer::Pass
        } else {
            CodexHookAnswer::Deny { reason: sentence }
        };
        assert_eq!(
            hook_call(
                &stopped,
                session_id,
                CodexHookEvent::PreToolUse,
                HELPER_THREAD
            )
            .await,
            Some(expected)
        );
        assert_eq!(
            stopped.is_stopped_with_every_agent(HELPER_THREAD),
            !is_released
        );
    }

    // One hook call of `event` on `thread_id`, through a dispatch point whose only answerer is
    // the stopped helpers; the arguments name the lead's conversation as the session, so only
    // `_meta` tells a helper's call.
    async fn hook_call(
        stopped: &Arc<CodexStoppedHelpers>,
        session_id: sidekicks_contracts::session::id::SessionId,
        event: CodexHookEvent,
        thread_id: &str,
    ) -> Option<CodexHookAnswer> {
        let event_name = match event {
            CodexHookEvent::PreToolUse => "PreToolUse",
            CodexHookEvent::PostToolUse => "PostToolUse",
        };
        let call = CodexHookCall {
            owner: CodexHookOwner {
                session_id,
                is_side_question: false,
            },
            arguments: Map::from_iter([
                ("hook_event_name".to_owned(), Value::from(event_name)),
                ("session_id".to_owned(), Value::from(LEAD_THREAD)),
            ]),
            meta: Map::from_iter([("threadId".to_owned(), Value::from(thread_id))]),
        };
        CodexHookDispatch::new(vec![Arc::clone(stopped) as _])
            .answer(event, call, &CancellationToken::new())
            .await
    }

    fn setup_refused(is_posture_rejection: bool) -> HelperStopReason {
        HelperStopReason::SetupRefused {
            refusal: RunSetupRefusal {
                cause: "the writable root '/gone/repo.git' could not be resolved".to_owned(),
                is_posture_rejection,
            },
        }
    }
}
