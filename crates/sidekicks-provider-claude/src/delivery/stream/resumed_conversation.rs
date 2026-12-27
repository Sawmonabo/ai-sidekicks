//! A resumed process must run the conversation it was resumed on. Claude Code names the session
//! it runs on most frames, so the first lead frame naming one settles it, and the lead frames
//! before it are held until then: one naming another session, or none named within the hold's
//! bound, fails the run holding the turn, which needs the person to recover it, and latches the
//! stream, so nothing more of the process reaches the session while it is stopped.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use sidekicks_contracts::provider::driver::recovery::RecoveryCondition;
use sidekicks_contracts::run::control::RunFailureCategory;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::record_readers::read_non_empty_string;
use sidekicks_provider::run::delivery::InboundDelivery;
use sidekicks_provider::run::state_entry::{RunStateEntry, RunStateReport};
use sidekicks_std::mutex_lock::lock;
use uuid::Uuid;

use super::body::read_frame_members;
use super::{ClaudeDeliveryStream, ClaudeSessionStream, bound};
use crate::delivery::messages::ClaudeMessageFrame;
use crate::event_normalizer::ClaudeWireFrameKind;
use crate::run::routes::ClaudeBoundRun;
use crate::session::conversation_file::{
    ClaudePromptCheckpoint, conversation_file_of, find_claude_taken_messages,
};
use crate::session::establishment::resume::ClaudeContinuedTurn;
use crate::session::state::LiveClaudeSession;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_provider::driver::session_control::held_run_continue::ContinueDispatch;

/// The interrupted lead's own prompt. Initializing a process does not prove it ran this turn.
pub(super) struct ClaudeResumePrompt {
    run: ClaudeBoundRun,
    number: SafeInt<1>,
    words: String,
    checkpoint: Option<ClaudePromptCheckpoint>,
    checked_file: bool,
    receipt: Box<dyn FnOnce(bool) + Send>,
}

impl ClaudeResumePrompt {
    async fn is_recorded(&mut self) -> bool {
        self.checked_file = true;
        let Some(checkpoint) = self.checkpoint.as_mut() else {
            return false;
        };
        matches!(
            tokio::time::timeout(
                crate::session::transport::CLAUDE_REQUEST_DEADLINE,
                checkpoint.contains(&self.words)
            )
            .await,
            Ok(Ok(true))
        )
    }
}

/// What one lead frame says of the conversation a resumed process runs.
pub(crate) enum ClaudeConversationReading {
    /// It names the conversation resumed, or no resume waits to be named: the frame is taken.
    Taken,
    /// It names no session while a resume waits to be named, so it is held until a frame does.
    Unnamed,
    /// The CLI discarded the original conversation. A missing id is still a reset.
    Reset {
        /// Its new transcript, if the provider supplied a valid id.
        replacement: Option<Uuid>,
    },
    /// It names another session than the conversation resumed.
    Other {
        /// The conversation the process was resumed on.
        resumed: String,
        /// The session the frame named.
        named: String,
    },
}

impl ClaudeSessionStream {
    /// The run whose turn this stream actually opened, even if its hold moved.
    pub(super) fn open_turn_run(&self) -> Option<ClaudeBoundRun> {
        self.lock().turn.as_ref().map(|turn| ClaudeBoundRun {
            run_id: turn.run_id,
            binding_id: turn.binding_id.clone(),
        })
    }

    /// Record only the interrupted turn's explicit answer. An ordinary resume has none.
    pub(crate) fn expect_resume_prompt(
        &self,
        turn: ClaudeContinuedTurn,
    ) -> Option<ContinueDispatch> {
        let dispatch = turn.dispatch?;
        *lock(&self.resume_prompt) = Some(ClaudeResumePrompt {
            run: turn.run,
            number: turn.turn_number,
            words: turn.prompt?,
            checkpoint: turn.checkpoint,
            checked_file: false,
            receipt: Box::new(dispatch.receipt()),
        });
        Some(dispatch)
    }

    /// Confirm on an exact lead metadata frame or a new record in the original file.
    /// Read the file at the first response and at the result or exit. Neither
    /// optional source can fail the resume or turn an unknown submission into a refusal.
    pub(super) async fn observe_resume_prompt(
        &self,
        lead: &ClaudeBoundRun,
        kind: &ClaudeWireFrameKind,
        frame: Option<&ClaudeMessageFrame>,
    ) {
        let Some(mut prompt) = lock(&self.resume_prompt).take() else {
            return;
        };
        if &prompt.run != lead || !self.owns_prompt(&prompt) {
            return;
        }
        let echo = lock(&self.resumed_conversation).is_none()
            && *kind == ClaudeWireFrameKind::User
            && frame.is_some_and(|message| message.is_resume_prompt(&prompt.words));
        let read =
            kind.is_result() || (!prompt.checked_file && *kind == ClaudeWireFrameKind::Assistant);
        if echo || (read && prompt.is_recorded().await) {
            (prompt.receipt)(true);
        } else if !kind.is_result() {
            *lock(&self.resume_prompt) = Some(prompt);
        }
    }

    fn owns_prompt(&self, prompt: &ClaudeResumePrompt) -> bool {
        !self.is_answering_other_conversation()
            && self.lock().turn.as_ref().is_some_and(|turn| {
                turn.run_id == prompt.run.run_id
                    && turn.binding_id == prompt.run.binding_id
                    && turn.turn_number == Some(prompt.number)
            })
    }

    /// The transcript may outlast the final frame. Before dropping this process's
    /// receipts, check its original turn or its own exact input ids once more.
    /// Missing evidence leaves the hand unconfirmed.
    pub(crate) async fn confirm_exit(self: &Arc<Self>, live: &LiveClaudeSession, bound: bool) {
        // No name on the stream still permits exact evidence in the requested
        // file. A contradictory name or a retired channel revokes the binding.
        if !bound {
            return;
        }
        let pending = lock(&self.resume_prompt).take();
        if let Some(mut prompt) = pending
            && self.owns_prompt(&prompt)
            && prompt.is_recorded().await
        {
            (prompt.receipt)(true);
        }
        let ids = self.lock_prompts().pending_continues(self);
        if ids.is_empty() {
            return;
        }
        let legs = &live.spawn_bound_legs;
        let read = async {
            let file = conversation_file_of(
                &legs.spawn_environment,
                legs.guest.as_deref(),
                &live.provider_session_id,
            )
            .await
            .ok()??;
            find_claude_taken_messages(&file, &ids).await.ok()
        };
        if let Ok(Some(found)) =
            tokio::time::timeout(crate::session::transport::CLAUDE_REQUEST_DEADLINE, read).await
        {
            let mut prompts = self.lock_prompts();
            for uuid in ids.iter().filter(|id| found.taken.contains(*id)) {
                let _taken = prompts.record_taken(self.session_id, uuid, None);
            }
        }
    }

    /// Holds the stream to `resume_handle`, the conversation a resume brings its process up on,
    /// which the process's first lead frame naming a session must name; set before it starts.
    pub(crate) fn expect_resumed_conversation(&self, resume_handle: String) {
        *lock(&self.resumed_conversation) = Some(resume_handle);
    }

    /// Reads the session the lead frame `text` names while a resume waits to be named: the first
    /// frame naming one settles the wait, and latches the stream where it names another session.
    pub(crate) fn read_resumed_conversation(
        &self,
        frame_kind: &str,
        text: &str,
    ) -> ClaudeConversationReading {
        if frame_kind == "conversation_reset" {
            *lock(&self.resumed_conversation) = None;
            self.is_answering_other_conversation
                .store(true, Ordering::Release);
            let replacement = read_frame_members(text).and_then(|members| {
                read_non_empty_string(&members, "new_conversation_id")?
                    .parse()
                    .ok()
            });
            return ClaudeConversationReading::Reset { replacement };
        }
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
    /// An exit warning describes missing writes, independently of the turn result.
    pub(crate) async fn report_lost_writes(
        &self,
        session: &ClaudeSessionStream,
        live: &LiveClaudeSession,
        text: &str,
        frame_kind: &str,
    ) {
        let members = read_frame_members(text).unwrap_or_default();
        let mut transcript = false;
        let mut config = false;
        let mut other = false;
        if let Some(lost) = members.get("lost").and_then(|lost| lost.as_array()) {
            for item in lost {
                match item.as_str() {
                    Some("transcript") => transcript = true,
                    Some("global_config") => config = true,
                    _ => other = true,
                }
            }
        }
        let mut missing = Vec::new();
        if transcript {
            let mut here = false;
            let mut elsewhere = false;
            if let Some(ids) = members
                .get("transcript_session_ids")
                .and_then(|v| v.as_array())
            {
                for id in ids
                    .iter()
                    .filter_map(|id| id.as_str())
                    .filter(|id| !id.is_empty())
                {
                    if id == live.provider_session_id {
                        here = true;
                    } else {
                        elsewhere = true;
                    }
                }
            }
            missing.push(match (here, elsewhere) {
                (true, false) => "some messages from this conversation",
                (true, true) => "some messages from this and other conversations",
                (false, true) => "some messages from other conversations",
                (false, false) => "some conversation messages",
            });
        }
        if config {
            missing.push("changes to ~/.claude.json");
        }
        if missing.is_empty() || other {
            missing.push("some session data");
        }
        let action = match read_non_empty_string(&members, "error_code") {
            Some("EDQUOT") => "Your storage quota is full. Free up space or increase the quota.",
            Some("ENOSPC") => "The disk is full. Free up space before continuing.",
            _ => "Check available disk space and file permissions before continuing.",
        };
        let words = format!(
            "Claude Code couldn’t save {}. {action}",
            missing.join(" and ")
        );
        self.send_warning(
            session,
            FreeFormText::new(words).expect("bounded write-loss notice fits"),
            frame_kind,
        )
        .await;
    }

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
        let reset = frame_kind == "conversation_reset";
        let detail = if reset {
            "Claude Code started a new conversation. Reopen the original session before continuing."
        } else {
            "Claude Code did not reopen the conversation"
        };
        let detail = FreeFormText::new(detail.to_owned()).expect("conversation notice fits");
        let routes = &self.dependencies.routes;
        let Some(lead) = lead.or_else(|| {
            if reset {
                // A later start may already be waiting on the closed pipe. Only
                // an actual open turn can supply a missing reader attribution.
                session.open_turn_run()
            } else {
                routes.lead_run_on(session.session_id)
            }
        }) else {
            if reset {
                self.send_warning(session, detail, frame_kind).await;
            }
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
                    provider_failure_detail: Some(detail),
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
            routes.note_turn_freed(session.session_id);
        }
        true
    }
}
