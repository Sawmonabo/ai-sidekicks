//! A resumed process must run the conversation it was resumed on. Claude Code names the session
//! it runs on most frames, so the first lead frame naming one settles it, and the lead frames
//! before it are held until then: one naming another session, or none named within the hold's
//! bound, fails the run holding the turn, which needs the person to recover it, and latches the
//! stream, so nothing more of the process reaches the session while it is stopped.

use std::sync::atomic::Ordering;

use sidekicks_contracts::provider::driver::recovery::RecoveryCondition;
use sidekicks_contracts::run::control::RunFailureCategory;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::record_readers::read_non_empty_string;
use sidekicks_provider::run::delivery::InboundDelivery;
use sidekicks_provider::run::state_entry::{RunStateEntry, RunStateReport};
use sidekicks_std::mutex_lock::lock;

use super::body::read_frame_members;
use super::{ClaudeDeliveryStream, ClaudeSessionStream, bound};
use crate::run::routes::ClaudeBoundRun;

/// What one lead frame says of the conversation a resumed process runs.
pub(crate) enum ClaudeConversationReading {
    /// It names the conversation resumed, or no resume waits to be named: the frame is taken.
    Taken,
    /// It names no session while a resume waits to be named, so it is held until a frame does.
    Unnamed,
    /// It names another session than the conversation resumed.
    Other {
        /// The conversation the process was resumed on.
        resumed: String,
        /// The session the frame named.
        named: String,
    },
}

impl ClaudeSessionStream {
    /// Holds the stream to `resume_handle`, the conversation a resume brings its process up on,
    /// which the process's first lead frame naming a session must name; set before it starts.
    pub(crate) fn expect_resumed_conversation(&self, resume_handle: String) {
        *lock(&self.resumed_conversation) = Some(resume_handle);
    }

    /// Reads the session the lead frame `text` names while a resume waits to be named: the first
    /// frame naming one settles the wait, and latches the stream where it names another session.
    pub(crate) fn read_resumed_conversation(&self, text: &str) -> ClaudeConversationReading {
        let Some(resumed) = lock(&self.resumed_conversation).clone() else {
            return ClaudeConversationReading::Taken;
        };
        let members = read_frame_members(text);
        let Some(named) = members
            .as_ref()
            .and_then(|members| read_non_empty_string(members, "session_id"))
        else {
            return ClaudeConversationReading::Unnamed;
        };
        *lock(&self.resumed_conversation) = None;
        if named == resumed {
            return ClaudeConversationReading::Taken;
        }
        self.is_answering_other_conversation
            .store(true, Ordering::Release);
        ClaudeConversationReading::Other {
            resumed,
            named: named.to_owned(),
        }
    }

    /// Latches the stream where a resume still waits to be named, as a process that named no
    /// session within the hold's bound reads as unconfirmed; answers the conversation resumed, or
    /// `None` when no resume waits.
    pub(crate) fn latch_unconfirmed_conversation(&self) -> Option<String> {
        let resumed = lock(&self.resumed_conversation).take()?;
        self.is_answering_other_conversation
            .store(true, Ordering::Release);
        Some(resumed)
    }

    /// Whether the process's resume named another conversation or none in time, so nothing more of
    /// the process reaches the session.
    pub(crate) fn is_answering_other_conversation(&self) -> bool {
        self.is_answering_other_conversation.load(Ordering::Acquire)
    }
}

impl ClaudeDeliveryStream {
    /// Fails the run holding the session's turn as its resumed process ran another conversation,
    /// or named none in time, read off a frame of `frame_kind`: `lead` as the reader stamped it,
    /// else the one holding it now, with the provider's failure and the person's recovery. Its
    /// turn and route go only once the failure is written, so a run the engine refused stays bound
    /// for the process's exit to end. Answers whether a run held the turn.
    pub(crate) async fn fail_other_conversation(
        &self,
        session: &ClaudeSessionStream,
        lead: Option<ClaudeBoundRun>,
        frame_kind: &str,
    ) -> bool {
        // Why the run failed when its resumed process did not run the conversation resumed.
        const CLAUDE_OTHER_CONVERSATION_DETAIL: &str =
            "Claude Code did not reopen the conversation";
        let routes = &self.dependencies.routes;
        let Some(lead) = lead.or_else(|| routes.lead_run_on(session.session_id)) else {
            return false;
        };
        let failed = RunStateReport {
            failure_category: Some(RunFailureCategory::ProviderFailure),
            recovery_condition: Some(RecoveryCondition::RecoveryNeeded),
            ..RunStateReport::new(
                lead.run_id,
                RunStateEntry::Failed {
                    intended_close: None,
                    failure_cause: None,
                    provider_failure_detail: Some(
                        FreeFormText::new(CLAUDE_OTHER_CONVERSATION_DETAIL.to_owned())
                            .expect("the other conversation's words fit a failure's detail"),
                    ),
                    process_exit: None,
                },
            )
        };
        let written = self
            .send(
                session,
                InboundDelivery::RunLifecycle {
                    binding: bound(&lead),
                    change: failed,
                    turn_end: None,
                    is_daemon_interrupt_end: false,
                },
                Some(frame_kind),
            )
            .await;
        if written.is_some() {
            session
                .lock()
                .settle_run_ended_outside_turn(routes, lead.run_id);
            routes.note_run_end_written(session.session_id);
        }
        true
    }
}
