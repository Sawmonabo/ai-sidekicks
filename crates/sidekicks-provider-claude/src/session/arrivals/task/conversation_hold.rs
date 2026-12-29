//! A resumed process's lead frames held until one names the session it runs. A frame naming the
//! conversation resumed lets what was held go on in order; one naming another, or none named
//! within the hold's bound, fails the run holding the turn and stops the process, and what was
//! held then reaches nothing of the session but the answers its callers wait on.
//!
//! A request is never held, since Claude Code waits on its answer. Of the hooks the daemon
//! registers, only a settings change can come before a turn's first frame naming the session, and
//! it reads the settings again, nothing a held frame sets; a tool's, a helper's, a turn end's or a
//! dialog's request follows the model's reply, whose frames name the session.

use std::mem;

use tokio::time::Instant;

use super::ClaudeSessionTask;
use crate::delivery::stream::resumed_conversation::ClaudeConversationReading;
use crate::run::routes::ClaudeBoundRun;
use crate::run::self_started_turns;
use crate::session::arrivals::{ClaudeOwnDelivery, ClaudeRoutedFrame};
use crate::session::process::ClaudeStreamFrame;
use crate::session::transport::CLAUDE_REQUEST_DEADLINE;

// How many arrivals a resumed process may queue before it names the session it runs; past it the
// resume reads as unconfirmed.
const CLAUDE_HELD_ARRIVALS_LIMIT: usize = 256;

/// An arrival held until a resumed process names the session it runs.
pub(super) enum ClaudeHeldArrival {
    /// A frame, the first held always a lead one naming no session.
    Frame(Box<ClaudeRoutedFrame>),
    /// The end of the lead's turn.
    Terminal,
    /// A delivery a caller off the task made.
    Deliver(ClaudeOwnDelivery),
}

/// What a resumed process's task holds until the process names the session it runs, and when the
/// resume reads as unconfirmed if none does: the request deadline after the first arrival held.
#[derive(Default)]
pub(super) struct ClaudeConversationHold {
    arrivals: Vec<ClaudeHeldArrival>,
    deadline: Option<Instant>,
}

impl ClaudeConversationHold {
    /// Whether anything is held, so what arrives next queues behind it.
    pub(super) fn is_holding(&self) -> bool {
        !self.arrivals.is_empty()
    }

    /// When the resume reads as unconfirmed, while anything is held.
    pub(super) fn deadline(&self) -> Option<Instant> {
        self.deadline
    }

    // Holds `arrival`, answering whether the hold passed its limit.
    fn hold(&mut self, arrival: ClaudeHeldArrival) -> bool {
        self.deadline
            .get_or_insert_with(|| Instant::now() + CLAUDE_REQUEST_DEADLINE);
        self.arrivals.push(arrival);
        self.arrivals.len() > CLAUDE_HELD_ARRIVALS_LIMIT
    }

    // The run the first held frame was read under and that frame's kind.
    fn first_frame(&self) -> Option<(Option<ClaudeBoundRun>, String)> {
        match self.arrivals.first()? {
            ClaudeHeldArrival::Frame(routed) => Some((
                routed.turn_at_read.lead.clone(),
                routed.frame.observation.frame_kind.clone(),
            )),
            ClaudeHeldArrival::Terminal | ClaudeHeldArrival::Deliver(_) => None,
        }
    }
}

impl ClaudeSessionTask {
    /// Takes one frame once a resumed process named the session it runs, holding a lead frame
    /// that names none before then, and what queues behind it, until one does.
    pub(super) async fn arrive_frame(&mut self, routed: Box<ClaudeRoutedFrame>) {
        let is_lead = routed.frame.observation.subagent_id.is_none();
        let frame_kind = routed.frame.observation.frame_kind.as_str();
        // The process may report missing lines after its last result, even after
        // a reset. Deliver only to the original session while it drains this channel.
        if is_lead && frame_kind == "system/session_writes_lost" {
            let slots = &self.services.self_started.start.slots;
            if slots.binds_channel(self.live.session_id, &self.live.channel) {
                self.services
                    .delivery
                    .report_lost_writes(&self.stream, &self.live, &routed.frame.text, frame_kind)
                    .await;
            }
            return;
        }
        if !self.is_bound() {
            return;
        }
        let reading = is_lead.then(|| {
            self.stream
                .read_resumed_conversation(frame_kind, &routed.frame.text)
        });
        match reading {
            Some(ClaudeConversationReading::Unnamed) => {
                self.hold_arrival(ClaudeHeldArrival::Frame(routed)).await;
            }
            Some(ClaudeConversationReading::Reset { replacement }) => {
                tracing::warn!(
                    session_id = %self.live.session_id,
                    original = %self.live.provider_session_id,
                    ?replacement,
                    "Claude Code replaced the conversation"
                );
                self.take_held_arrivals().await;
                self.stop_other_conversation(
                    routed.turn_at_read.lead.clone(),
                    frame_kind,
                    None,
                    "conversation reset",
                )
                .await;
            }
            Some(ClaudeConversationReading::Other { resumed, named }) => {
                self.take_held_arrivals().await;
                let lead = routed.turn_at_read.lead.clone();
                let opening = Some(&routed.frame);
                let cause = format!("resumed {resumed}, named {named}");
                self.stop_other_conversation(lead, frame_kind, opening, &cause)
                    .await;
            }
            None if self.hold.is_holding() => {
                self.hold_arrival(ClaudeHeldArrival::Frame(routed)).await;
            }
            Some(ClaudeConversationReading::Taken) | None => {
                self.take_held_arrivals().await;
                if !routed
                    .frame
                    .conflicts_with_session(&self.live.provider_session_id)
                {
                    self.take_routed_frame(routed).await;
                }
            }
        }
    }

    /// Holds `arrival` behind the frames a resumed process sent before naming the session it runs;
    /// past the hold's limit the resume reads as unconfirmed.
    pub(super) async fn hold_arrival(&mut self, arrival: ClaudeHeldArrival) {
        if self.hold.hold(arrival) {
            self.settle_unconfirmed_conversation().await;
        }
    }

    /// Ends a resume whose process named no session within the hold's deadline or limit as one
    /// naming another conversation ends, since the conversation it runs is unconfirmed.
    pub(super) async fn settle_unconfirmed_conversation(&mut self) {
        let first = self.hold.first_frame();
        let resumed = if self.is_bound() {
            self.stream.latch_unconfirmed_conversation()
        } else {
            None
        };
        self.take_held_arrivals().await;
        if let (Some(resumed), Some((lead, frame_kind))) = (resumed, first) {
            let cause = format!("resumed {resumed}, named none in time");
            self.stop_other_conversation(lead, &frame_kind, None, &cause)
                .await;
        }
    }

    /// Takes what was held while the process named no session, in the order it arrived.
    pub(super) async fn take_held_arrivals(&mut self) {
        let held = mem::take(&mut self.hold);
        for arrival in held.arrivals {
            match arrival {
                ClaudeHeldArrival::Frame(routed) => self.take_routed_frame(routed).await,
                ClaudeHeldArrival::Terminal => self.take_turn_end().await,
                ClaudeHeldArrival::Deliver(delivery) => self.take_delivery(delivery).await,
            }
        }
    }

    // Fails the run holding the turn of a resumed process that did not run the conversation
    // resumed, read off a frame of `frame_kind`, and stops the process. A turn no run holds whose
    // `system/init` named the other session, `opening`, is Claude Code's own, so the session's own
    // run opens for it to fail; where no run fails, why, `cause`, is recorded.
    async fn stop_other_conversation(
        &self,
        lead: Option<ClaudeBoundRun>,
        frame_kind: &str,
        opening: Option<&ClaudeStreamFrame>,
        cause: &str,
    ) {
        let services = &self.services;
        let live = &self.live;
        if lead.is_none()
            && let Some(frame) = opening
        {
            services
                .self_started
                .open_for_frame(live, &self.stream, frame, false)
                .await;
        }
        // Claim the slot before the failure frees the turn, so a waiting start cannot write to
        // this process. The close waits for this task before it retires the run's route.
        services.restarts.close_other_conversation(live);
        let is_failed = services
            .delivery
            .fail_other_conversation(&self.stream, lead, frame_kind)
            .await;
        if !is_failed && frame_kind != "conversation_reset" {
            let what = "Claude Code did not reopen the conversation and no run failed for it";
            self_started_turns::report(live, frame_kind, what, cause);
        }
    }
}
