//! The command a guarded opening needs at the instant the writer accepts the frame.
//! Only exact names can override the reset alias or supply the bundled review.

use std::sync::Arc;

use sidekicks_contracts::run::id::RunId;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::RunOpeningItem;
use sidekicks_provider::outbound_text::{OutboundText, OutboundTextOrigin};
use sidekicks_std::mutex_lock::lock;

use super::{ClaudeRunStart, OpeningSource, claude_run_refusal};
use crate::session::controls::{CLAUDE_REVIEW_SKILL_NAME, require_review_skill};
use crate::session::errors::{ClaudeSessionError, ClaudeSessionUnavailableReason};
use crate::session::state::LiveClaudeSession;
use crate::session::transport::user_message::{
    CLAUDE_RESET_REFUSAL_SENTENCE, ClaudeContinueWrite, reset_refusal,
};

/// A protected word, an explicitly requested review, or ordinary text.
#[derive(Clone, Copy)]
pub(crate) enum ClaudeCommandCheck {
    /// No command check for this message.
    Ordinary,
    /// A reset that the app never sends.
    Reset,
    /// Claude's reset alias can instead invoke a user-defined command.
    CustomNew,
    /// The app is invoking this provider-owned command, never a project override.
    Builtin(&'static str),
}

impl ClaudeCommandCheck {
    /// A protected word matches the whole first token. Do not trim or change case.
    pub(crate) fn read(text: &str, review: bool) -> Self {
        if review {
            return Self::Builtin(CLAUDE_REVIEW_SKILL_NAME);
        }
        match text.split(char::is_whitespace).next() {
            Some("/clear" | "/reset") => Self::Reset,
            Some("/new") => Self::CustomNew,
            _ => Self::Ordinary,
        }
    }

    /// Reject a reset or missing builtin before taking a turn or reserving a message.
    pub(crate) fn check(self, live: &LiveClaudeSession) -> Result<(), DriverError> {
        match self {
            Self::Builtin(CLAUDE_REVIEW_SKILL_NAME) => require_review_skill(live),
            _ if self.allowed(live) => Ok(()),
            Self::Builtin(name) => Err(ClaudeSessionError::Unavailable {
                reason: ClaudeSessionUnavailableReason::CommandAbsent,
                detail: Some(format!("/{name}")),
                session_id: Some(live.session_id),
                run_id: None,
            }
            .into()),
            _ => Err(reset_refusal().into()),
        }
    }

    pub(super) fn allowed(self, live: &LiveClaudeSession) -> bool {
        match self {
            Self::Ordinary => true,
            Self::Reset => false,
            Self::CustomNew => live.commands.custom("new"),
            Self::Builtin(name) => live.commands.builtin(name),
        }
    }

    /// An intervening discovery push can withdraw a command while stdin is blocked.
    pub(crate) fn guard(
        self,
        start: &ClaudeRunStart,
        live: &Arc<LiveClaudeSession>,
        run: Option<RunId>,
        settle: impl FnOnce(bool) + Send + 'static,
    ) -> Option<ClaudeContinueWrite> {
        if matches!(self, Self::Ordinary) {
            return None;
        }
        let start = start.clone();
        let process = Arc::downgrade(live);
        let admission = live.account.admission();
        let posture = lock(&live.settings).execution_posture.clone();
        let turn = start.routes.turn_mark(live.session_id);
        Some(ClaudeContinueWrite::new(
            None,
            move || {
                process.upgrade().is_some_and(|live| {
                    start.accepts_frame(&live)
                        && admission
                            .as_ref()
                            .is_some_and(|(_, payer)| payer.strong_count() > 0)
                        && lock(&live.settings).execution_posture == posture
                        && start.routes.turn_mark(live.session_id) == turn
                        && run.is_none_or(|id| {
                            start
                                .routes
                                .lead_run_on(live.session_id)
                                .is_some_and(|lead| lead.run_id == id)
                        })
                        && self.allowed(&live)
                })
            },
            settle,
        ))
    }
}

impl OpeningSource<'_> {
    pub(super) fn check_command(
        &self,
        live: &LiveClaudeSession,
        text: &OutboundText,
    ) -> Result<ClaudeCommandCheck, DriverError> {
        if let Self::Daemon(_, Some(name)) = self {
            let command = ClaudeCommandCheck::Builtin(name);
            command.check(live)?;
            return Ok(command);
        }
        if text.origin == OutboundTextOrigin::SystemNarration {
            return Ok(ClaudeCommandCheck::Ordinary);
        }
        let review = match self {
            Self::Message(params, _) => {
                matches!(params.opening.item, RunOpeningItem::Review { .. })
            }
            Self::Daemon(..) | Self::Narration(..) => false,
        };
        let command = ClaudeCommandCheck::read(&text.text, review);
        command.check(live).map_err(|error| {
            if review {
                error
            } else {
                claude_run_refusal(live, CLAUDE_RESET_REFUSAL_SENTENCE.to_owned()).unwrap_or(error)
            }
        })?;
        Ok(command)
    }
}

impl ClaudeRunStart {
    /// Whether this process currently advertises this exact command outside its terminal.
    pub(crate) fn lists_command(&self, live: &LiveClaudeSession, name: &str) -> bool {
        self.slots.binds_channel(live.session_id, &live.channel) && live.commands.builtin(name)
    }
}
