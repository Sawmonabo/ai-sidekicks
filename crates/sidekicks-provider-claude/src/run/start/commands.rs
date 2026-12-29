//! The command a guarded opening needs at the instant the writer accepts the frame.
//! Only exact names can override the reset alias or supply the bundled review.

use std::sync::Arc;

use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueuedSkillPick;
use sidekicks_contracts::wire::text::is_ecmascript_whitespace;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::RunOpeningItem;
use sidekicks_provider::driver::error_causes::{actionable_refusal, session_process_unavailable};
use sidekicks_provider::outbound_text::{OutboundText, OutboundTextOrigin};
use sidekicks_std::mutex_lock::lock;

use super::{ClaudeRunStart, OpeningSource, claude_run_refusal};
use crate::DESCRIPTOR;
use crate::goals::{CLAUDE_GOAL_COMMAND_NAME, ClaudeGoalCommand};
use crate::session::controls::{CLAUDE_REVIEW_SKILL_NAME, require_review_skill};
use crate::session::errors::{ClaudeSessionError, ClaudeSessionUnavailableReason};
use crate::session::state::LiveClaudeSession;
use crate::session::transport::user_message::{ClaudeContinueWrite, reset_refusal};

/// A typed name, a protected word, an app command, or ordinary text.
#[derive(Clone)]
pub(crate) enum ClaudeCommandCheck {
    /// A goal command on the addressed conversation, including a confirming read.
    Goal(ClaudeGoalCommand),
    /// The actual process must still grant each selected source, including after a hold.
    Selected(Vec<QueuedSkillPick>, Box<Self>),
    /// No command check for this message.
    Ordinary,
    /// A reset that the app never sends.
    Reset,
    /// Claude's reset alias can instead invoke a user-defined command.
    CustomNew,
    /// Preserve arguments too. A replacement alias can acquire a protected setting.
    Typed(Arc<str>),
    /// The app is invoking this provider-owned command, never a project override.
    Builtin(&'static str),
}

impl ClaudeCommandCheck {
    /// Retain the source identities alongside the already expanded words.
    pub(crate) fn with_skills(self, skills: &[QueuedSkillPick]) -> Self {
        if skills.is_empty() {
            self
        } else {
            Self::Selected(skills.to_vec(), Box::new(self))
        }
    }

    fn check_skills(
        live: &LiveClaudeSession,
        skills: &[QueuedSkillPick],
    ) -> Result<(), DriverError> {
        let pack = lock(&live.spawn_bound_legs.skill_pack);
        for pick in skills {
            if !pack.grants.iter().any(|grant| &grant.source == pick) {
                return Err(DriverError::SkillNotListed(Box::new(pick.clone())));
            }
        }
        Ok(())
    }

    /// A protected word matches the whole first token. Do not trim or change case.
    pub(crate) fn read(text: &str, review: bool) -> Self {
        if review {
            return Self::Builtin(CLAUDE_REVIEW_SKILL_NAME);
        }
        let Some(typed) = text.strip_prefix('/') else {
            return Self::Ordinary;
        };
        match typed.split(is_ecmascript_whitespace).next() {
            Some("clear" | "reset") => Self::Reset,
            Some("new") => Self::CustomNew,
            None | Some("") => Self::Ordinary,
            Some(_) => Self::Typed(Arc::from(typed)),
        }
    }

    /// Reject a reset, restricted command or missing builtin before dispatch.
    pub(crate) fn check(&self, live: &LiveClaudeSession) -> Result<(), DriverError> {
        match self {
            Self::Selected(skills, command) => {
                Self::check_skills(live, skills)?;
                command.check(live)
            }
            Self::Goal(command) => {
                if !command.addresses(live) {
                    return Err(session_process_unavailable(live.session_id).into());
                }
                Self::Builtin(CLAUDE_GOAL_COMMAND_NAME).check(live)
            }
            Self::Builtin(CLAUDE_REVIEW_SKILL_NAME) => require_review_skill(live),
            Self::Typed(typed) => match live
                .commands
                .typed_refusal(typed, &live.initialize.output_styles)
            {
                None => Ok(()),
                Some(reason) => Err(actionable_refusal(
                    &DESCRIPTOR.provider_id(),
                    reason,
                    RefusalCode::ProviderUnavailable,
                    std::io::Error::other(reason),
                )
                .into()),
            },
            _ if self.allowed(live) => Ok(()),
            Self::Builtin(name) => Err(ClaudeSessionError::Unavailable {
                reason: ClaudeSessionUnavailableReason::CommandAbsent,
                detail: Some(format!("/{name}")),
                session_id: Some(live.session_id),
                run_id: None,
            }
            .into()),
            Self::Ordinary | Self::Reset | Self::CustomNew => Err(reset_refusal().into()),
        }
    }

    /// A local refusal on the opening belongs to the run's failure record.
    pub(super) fn check_opening(&self, live: &LiveClaudeSession) -> Result<(), DriverError> {
        self.check(live).map_err(|error| {
            if !matches!(self, Self::Builtin(_) | Self::Goal(_))
                && let DriverError::Refused(refusal) = &error
            {
                return claude_run_refusal(live, refusal.message.clone()).unwrap_or(error);
            }
            error
        })
    }

    pub(super) fn allowed(&self, live: &LiveClaudeSession) -> bool {
        match self {
            Self::Selected(skills, command) => {
                Self::check_skills(live, skills).is_ok() && command.allowed(live)
            }
            Self::Ordinary => true,
            Self::Reset => false,
            Self::CustomNew => live.commands.custom("new"),
            Self::Typed(typed) => live
                .commands
                .typed_refusal(typed, &live.initialize.output_styles)
                .is_none(),
            Self::Builtin(name) => live.commands.builtin(name),
            Self::Goal(command) => {
                command.addresses(live) && live.commands.builtin(CLAUDE_GOAL_COMMAND_NAME)
            }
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
        if let Self::Daemon(_, Some(command)) = self {
            command.check(live)?;
            return Ok(command.clone());
        }
        let review = match self {
            Self::Message(params, _) => {
                matches!(params.opening.item, RunOpeningItem::Review { .. })
            }
            Self::Daemon(..) | Self::Narration(..) => false,
        };
        // A hand-over carries the person's selections alongside the brief.
        // Check the sources again at stdin without interpreting the brief as a command.
        let mut command = if text.origin == OutboundTextOrigin::SystemNarration {
            ClaudeCommandCheck::Ordinary
        } else {
            ClaudeCommandCheck::read(&text.text, review)
        };
        if let Self::Message(params, _) = self
            && let RunOpeningItem::Message { skills, .. } = &params.opening.item
        {
            command = command.with_skills(skills);
        }
        command.check_opening(live)?;
        Ok(command)
    }
}

impl ClaudeRunStart {
    /// Whether this process currently advertises this exact command outside its terminal.
    pub(crate) fn lists_command(&self, live: &LiveClaudeSession, name: &str) -> bool {
        self.slots.binds_channel(live.session_id, &live.channel) && live.commands.builtin(name)
    }
}
