//! The controls on a live Claude Code session as a whole, each answered on Claude Code's own
//! means: Build or Plan, the commands the daemon answers itself (the output style and the advisor
//! for this one session), a side question in a one-turn process that keeps nothing, locked down
//! when another session asks it, Claude Code's own review as the session's own run, and the follow
//! of the command list, idle or busy.

use std::collections::HashMap;
use std::error::Error;
use std::sync::{Arc, Mutex, MutexGuard};

use futures::future::BoxFuture;
use serde_json::{Map, Value};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::capabilities::ExecutionPosture;
use sidekicks_contracts::provider::driver::commands::ProviderCommandListResponse;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::session::controls::events::{
    SessionNotice, SessionNoticePostedPayload, SessionSideQuestionAnsweredPayload,
};
use sidekicks_contracts::session::controls::methods::{
    PermissionLevel, SessionMode, SideQuestionId, SideQuestionText,
};
use sidekicks_contracts::session::events::{
    SessionAdvisorChangedPayload, SessionOutputStyleChangedPayload,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::text::{FreeFormText, TextError};
use sidekicks_platforms::PathRules;
use sidekicks_policy::ask_rule::ProviderAskRule;
use sidekicks_provider::callback_tools::spawn_binding::CallbackToolSpawnBinding;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::diagnostics::DriverDiagnosticKind;
use sidekicks_provider::driver::error_causes::side_question_refusal;
use sidekicks_provider::driver::session_control::{
    SessionCommandAnswer, SideQuestionPurpose, UpdatePermissionLevelParams, UpdateSessionModeParams,
};
use sidekicks_provider::outbound_text::{OutboundText, OutboundTextOrigin};
use sidekicks_provider::port::in_process_tool_servers::InProcessToolServers;
use sidekicks_provider::port::session_rules::SessionRulePort;
use sidekicks_provider::port::tool_server_route::ToolServerConversation;
use sidekicks_provider::port::usage_sink::MeteredUsageOwner;
use sidekicks_provider::run::delivery::{InboundDelivery, InboundOutcome, SessionScopedRow};
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::port_registration::PortRegistration;
use sidekicks_workspace::git::worktree::staged_changes::StagedChangesWorktrees;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::delivery::commands::{ClaudeCommandChannel, ClaudeCommandChannels};
use crate::delivery::system::{ClaudeCommandLifecycle, read_claude_command_lifecycle};
use crate::event_normalizer::{ClaudeWireFrameKind, is_claude_result_frame_kind};
use crate::hooks::helper_limit::copy::ClaudeSessionHelperCount;
use crate::pricing::{ClaudeOneTurnCharge, ClaudeOneTurnPricing};
use crate::run::start::ClaudeRunStart;
use crate::session::answered_commands::{
    ClaudeAnsweredCommand, ClaudeAttachedAdvisor, ClaudeCommandOutcome, answer_claude_advisor,
    answer_claude_output_style, read_claude_answered_command, read_claude_attached_advisor,
};
use crate::session::arrivals::deliver_in_session_order;
use crate::session::errors::{ClaudeSessionError, record_unheard_claude_failure};
use crate::session::establishment::context::ClaudeSpawnContextError;
use crate::session::establishment::spawn_sources::ClaudeSpawnSources;
use crate::session::idle_sleep::ClaudeSideQuestionHold;
use crate::session::permission_level::{claude_permission_mode_for, move_claude_permission_level};
use crate::session::permissions::{
    ClaudePermissionSendTurn, hold_claude_permission_sends, read_claude_session_rules,
    resend_claude_permissions,
};
use crate::session::resting_listing::ClaudeRestingListingReads;
use crate::session::state::LiveClaudeSession;
use crate::session::transport::control::{
    ClaudeControlRequest, ClaudeFlagSettings, ClaudePermissionMode, ClaudeSettingsReply,
};
use crate::session::transport::declarations::ClaudeInitializeDeclaration;
use crate::session::transport::spawn_legs::ClaudeSpawnBoundLegs;
use crate::spawn::launch::ClaudeLaunchError;
use crate::spawn::launch::bring_up::{
    ClaudeRunVisibility, ClaudeSessionSpawn, open_claude_tool_servers,
};
use crate::spawn::launch::installed_build::ClaudeProcessStarts;
use crate::spawn::launch::one_turn::{
    ClaudeOneTurnOutcome, ClaudeOneTurnReply, ClaudeOneTurnRequest,
};
use crate::spawn::settings::launch_held::ClaudeRulesChange;
use crate::spawn::settings::{ClaudePreApprovals, ClaudeSessionAdvisor};

mod command_list;
mod review;
mod staged_review;

pub(crate) use review::{require_review_skill, review_text};

/// Reads a session's command list as the driver answers it now; `None` before it holds one.
pub(crate) type ClaudeCommandListReader =
    Box<dyn Fn(SessionId) -> Option<ProviderCommandListResponse> + Send + Sync>;

// A review running as the session's own turn: its finish waits for its start notice, so the two
// always land in that order.
#[derive(Default)]
struct ClaudeReviewProgress {
    is_started_posted: bool,
    has_ended: bool,
}

// What the controls follow per session.
#[derive(Default)]
struct ClaudeControlTables {
    followers: command_list::ClaudeCommandFollowers,
    reviews: HashMap<SessionId, ClaudeReviewProgress>,
}

/// Build or Plan, style, advisor, side questions, reviews and the follow of the command list.
pub(crate) struct ClaudeSessionControls {
    run_start: ClaudeRunStart,
    starts: Arc<dyn ClaudeProcessStarts>,
    // Where a staged review's process reads the person's tool servers from.
    sources: Arc<ClaudeSpawnSources>,
    staged_changes: StagedChangesWorktrees,
    session_rules: Arc<PortRegistration<Arc<dyn SessionRulePort>>>,
    in_process_tool_servers: Arc<PortRegistration<Arc<dyn InProcessToolServers>>>,
    read_commands: ClaudeCommandListReader,
    // Reads the command list of a session with no live list, the one process it starts shared.
    resting_listings: ClaudeRestingListingReads,
    command_channels: Arc<ClaudeCommandChannels>,
    one_turn_pricing: Arc<ClaudeOneTurnPricing>,
    // The helper limit a copy's helpers count under with its session's.
    helper_count: ClaudeSessionHelperCount,
    // The one-turn processes whose spend is recorded apart from their caller, and the answers a
    // copy's freed slot admits, which the daemon's stop waits for.
    recorded_turns: TaskTracker,
    tables: Arc<Mutex<ClaudeControlTables>>,
}

/// The copy a one-turn process runs on, composed once awaited; fails as its context, legs or
/// model catalog cannot be read.
pub(crate) type ClaudeCopyComposition =
    BoxFuture<'static, Result<ClaudeSideQuestionCopy, Box<dyn Error + Send + Sync>>>;

/// How far a one-turn process may act.
#[derive(Clone)]
pub(crate) enum ClaudeOneTurnReach {
    /// As the session's own process: with its rules, the person's settings files and tool servers
    /// and the daemon's tool servers, in `permission_mode` where given and else its level's own.
    Session {
        /// The mode in place of the level's own.
        permission_mode: Option<ClaudePermissionMode>,
        /// The callback-tool installation that answers its calls to the daemon's tool servers.
        callback_tools: Arc<CallbackToolSpawnBinding>,
    },
    /// A copy that answers the person: plan mode, which runs nothing, with the session's rules and
    /// the person's settings files and no tool server, the daemon's or the person's, since its
    /// calls of the daemon's would run on no run of the session.
    Plan,
    /// Read only: in `dontAsk`, pre-approved nothing and holding no tool server, so it asks no one
    /// and refuses whatever would need an approval; only deny rules hold, the session's own and
    /// the person's.
    LockedDown {
        /// The person's own deny rules, read from the settings files the process does not load.
        person_deny_rules: Vec<String>,
    },
}

/// The copy a side question runs on: the legs at the session's full model id, the account, the
/// conversation copied and how far it may act.
pub(crate) struct ClaudeSideQuestionCopy {
    /// The legs the copy starts on.
    pub(crate) legs: ClaudeSpawnBoundLegs,
    /// The account it runs on.
    pub(crate) provider_account_id: ProviderAccountId,
    /// The conversation copied, which the copy resumes.
    pub(crate) parent_provider_session_id: String,
    /// How far the copy may act: plan mode for the person, locked down for another session's ask.
    pub(crate) reach: ClaudeOneTurnReach,
}

impl ClaudeSideQuestionCopy {
    /// The copy of `live`'s own conversation, at the session's `Auto memory` switch as `sources`
    /// resolve it now. Fails as the session's spawn context cannot be resolved.
    pub(crate) async fn of_live(
        live: &LiveClaudeSession,
        sources: &ClaudeSpawnSources,
    ) -> Result<Self, ClaudeSpawnContextError> {
        let auto_memory = sources.resolve_live_spawn_context(live).await?.auto_memory;
        Ok(Self {
            legs: without_credential_prompts(one_turn_legs(live, None, None, auto_memory)),
            provider_account_id: live.admitted_provider_account_id(),
            parent_provider_session_id: live.provider_session_id.clone(),
            reach: ClaudeOneTurnReach::Plan,
        })
    }
}

impl ClaudeSessionControls {
    /// The controls, which start the session's own runs through `run_start`, its one-turn
    /// processes through `starts`, a staged review's with the person's tool servers read through
    /// `sources` and on a channel of `command_channels`, whose spend `one_turn_pricing` records and
    /// prices on `recorded_turns`, the tasks `helper_count` answers on, and whose helpers count
    /// through `helper_count`, and read its command list through `read_commands`, else at rest
    /// through `resting_listings`.
    #[expect(
        clippy::too_many_arguments,
        reason = "the controls take each port and service their session's controls reach"
    )]
    pub(crate) fn new(
        run_start: ClaudeRunStart,
        starts: Arc<dyn ClaudeProcessStarts>,
        sources: Arc<ClaudeSpawnSources>,
        staged_changes: StagedChangesWorktrees,
        session_rules: Arc<PortRegistration<Arc<dyn SessionRulePort>>>,
        in_process_tool_servers: Arc<PortRegistration<Arc<dyn InProcessToolServers>>>,
        read_commands: ClaudeCommandListReader,
        resting_listings: ClaudeRestingListingReads,
        command_channels: Arc<ClaudeCommandChannels>,
        one_turn_pricing: ClaudeOneTurnPricing,
        helper_count: ClaudeSessionHelperCount,
        recorded_turns: TaskTracker,
    ) -> Self {
        Self {
            run_start,
            starts,
            sources,
            staged_changes,
            session_rules,
            in_process_tool_servers,
            read_commands,
            resting_listings,
            command_channels,
            one_turn_pricing: Arc::new(one_turn_pricing),
            helper_count,
            recorded_turns,
            tables: Arc::new(Mutex::new(ClaudeControlTables::default())),
        }
    }

    /// Runs `turn`, one unkept turn of a one-turn process, and records and prices what it spent as
    /// `charge` however it ended, on a task the daemon's stop waits for, so a caller that stops
    /// waiting still has the spend recorded; answers the turn's reply, a task that ended
    /// unfinished as a build failure.
    pub(crate) async fn run_recorded_turn(
        &self,
        turn: impl Future<Output = ClaudeOneTurnOutcome> + Send + 'static,
        charge: ClaudeOneTurnCharge,
    ) -> Result<ClaudeOneTurnReply, ClaudeLaunchError> {
        let pricing = Arc::clone(&self.one_turn_pricing);
        let recorded = self.recorded_turns.spawn(async move {
            let outcome = turn.await;
            if let Some(spend) = outcome.spend {
                pricing.record(spend, charge).await;
            }
            outcome.reply
        });
        recorded.await.unwrap_or_else(|error| {
            Err(ClaudeLaunchError::Build(DriverError::Internal(Box::new(
                error,
            ))))
        })
    }

    /// Waits for every turn [`Self::run_recorded_turn`] runs to end with its spend recorded; once
    /// the processes are stopped, that is at most the stop's own bound and one record.
    pub(crate) async fn wait_for_recorded_turns(&self) {
        self.recorded_turns.close();
        self.recorded_turns.wait().await;
    }

    /// Moves the session between Build and Plan from its next turn: Plan is Claude Code's `plan`
    /// mode and Build its level's own mode, stored once Claude Code takes it. A move that follows
    /// a mode Claude Code reported running sends nothing and takes that mode as the one the
    /// process runs, the level unchanged. Refused `session.mode.notOffered` in Claude Code's words
    /// when it refuses the mode; fails as the request fails.
    pub(crate) async fn update_session_mode(
        &self,
        live: &LiveClaudeSession,
        params: &UpdateSessionModeParams,
    ) -> Result<(), DriverError> {
        let mode = params.mode;
        let level = lock(&live.settings)
            .execution_posture
            .as_ref()
            .map(ExecutionPosture::permission_level);
        let permission_mode = match mode {
            SessionMode::Plan => ClaudePermissionMode::Plan,
            SessionMode::Build => claude_permission_mode_for(level),
        };
        if params.is_provider_reported {
            lock(&live.settings).session_mode = mode;
            live.permission_mode.adopt_report(permission_mode);
            return Ok(());
        }
        // Held until the reply, so the report the send causes is known as the daemon's own.
        let send = live.permission_mode.begin_send(permission_mode);
        live.channel
            .send_control_request(ClaudeControlRequest::SetPermissionMode {
                mode: permission_mode,
            })
            .await
            .map_err(|error| {
                match error.into_refusal_as(
                    RefusalCode::SessionModeNotOffered,
                    "Claude Code refused the mode",
                ) {
                    Ok(refusal) => DriverError::from(refusal),
                    Err(error) => error.into(),
                }
            })?;
        send.acknowledge();
        lock(&live.settings).session_mode = mode;
        Ok(())
    }

    /// Moves the live session to the level Claude Code reported running, as
    /// [`move_claude_permission_level`] does a reported move holding `turn`, and tells the person
    /// when Claude Code reported Sandboxed where the sandbox cannot start. Fails as the move fails.
    pub(crate) async fn follow_reported_level(
        &self,
        turn: &ClaudePermissionSendTurn,
        live: &LiveClaudeSession,
        params: &UpdatePermissionLevelParams,
        can_run_sandbox: bool,
        session_rules: &[ProviderAskRule],
    ) -> Result<(), DriverError> {
        let moved = move_claude_permission_level(
            turn,
            live,
            params,
            can_run_sandbox,
            session_rules,
            PathRules::NATIVE,
        )
        .await?;
        if moved.sandbox_unavailable {
            self.post_notice(
                params.session_id,
                SessionNotice::LevelUnavailable {
                    session_id: params.session_id,
                    level: PermissionLevel::Sandboxed,
                },
            )
            .await;
        }
        Ok(())
    }

    /// Resends the live session's permissions with its rules in force once a settings file
    /// changed, so the folders the person's own settings add, and the allows they get, follow the
    /// file; a failure is recorded, since nothing waits on it.
    pub(crate) async fn follow_settings_change(&self, live: &LiveClaudeSession) {
        let resent = async {
            let turn = hold_claude_permission_sends(live.session_id).await;
            let in_force = read_claude_session_rules(&self.session_rules, live.session_id)
                .await
                .map_err(DriverError::Internal)?;
            resend_claude_permissions(
                &turn,
                live,
                &in_force,
                &ClaudeRulesChange::SettingsChanged,
                PathRules::NATIVE,
            )
            .await
            .map_err(DriverError::from)
        };
        if let Err(error) = resent.await {
            record_unheard_claude_failure(
                DriverDiagnosticKind::ProcessReportFailed,
                live.session_id,
                "a permissions send after a settings file changed",
                &error,
            );
        }
    }

    /// Answers typed text that is a command the daemon answers itself, for this session alone:
    /// `/output-style` and `/advisor` with a value the session takes apply it, stored, with a line
    /// only once Claude Code's settings confirm it; with none or another they list what the
    /// session holds; a `/config` key a control owns is answered with no line. Any other text goes
    /// as typed. Fails as Claude Code refuses the change.
    pub(crate) async fn answer_session_command(
        &self,
        live: &LiveClaudeSession,
        text: &str,
    ) -> Result<SessionCommandAnswer, ClaudeSessionError> {
        let Some(command) = read_claude_answered_command(text) else {
            return Ok(SessionCommandAnswer::NotAnswered {});
        };
        let choices = live.command_choices.clone().await;
        let line = match command {
            ClaudeAnsweredCommand::OutputStyle { argument } => {
                let current = lock(&live.settings)
                    .output_style
                    .clone()
                    .or_else(|| live.initialize.output_style.clone());
                match answer_claude_output_style(
                    &argument,
                    &live.initialize.output_styles,
                    current.as_deref(),
                    &choices.output_styles,
                ) {
                    ClaudeCommandOutcome::Apply(style) => self
                        .set_output_style(live, &style)
                        .await?
                        .then(|| format!("Output style set to {style}.")),
                    ClaudeCommandOutcome::Listing { line } => Some(line),
                }
            }
            ClaudeAnsweredCommand::Advisor { argument } => {
                let (current, attached) = {
                    let settings = lock(&live.settings);
                    (
                        settings.advisor.model().map(str::to_owned),
                        settings.attached_advisor.clone(),
                    )
                };
                let display_name = |model: &str| display_name_of(live, model);
                match answer_claude_advisor(
                    &argument,
                    current.as_deref(),
                    &attached,
                    &choices.advisor,
                    &display_name,
                ) {
                    ClaudeCommandOutcome::Apply(advisor) => {
                        let attached = self.set_advisor_model(live, advisor.as_deref()).await?;
                        confirmed_advisor_line(live, advisor.as_deref(), &attached)
                    }
                    ClaudeCommandOutcome::Listing { line } => Some(line),
                }
            }
            ClaudeAnsweredCommand::Config => None,
        };
        Ok(SessionCommandAnswer::Answered { line })
    }

    /// Asks `question` on the copy of the conversation `copy` composes, in a one-turn process that
    /// keeps nothing and acts as far as the copy's reach lets it, and resolves to the answer once
    /// it is answered: the person's answer is appended as a row, while the session is never told
    /// of another session's ask; the copy's own spend is recorded on the session's `binding_id`,
    /// and `hold` keeps the session awake until then. Refused `session.sideQuestion.refused` when
    /// the model refuses the question; fails as the copy cannot be composed or its turn fails, and
    /// when its words cannot be stored.
    #[expect(
        clippy::too_many_arguments,
        reason = "the question, who asks it, where its spend is recorded and the hold that keeps \
                  its session awake"
    )]
    pub(crate) async fn ask_side_question(
        &self,
        session_id: SessionId,
        purpose: SideQuestionPurpose,
        binding_id: RuntimeBindingId,
        side_question_id: SideQuestionId,
        question: String,
        copy: ClaudeCopyComposition,
        _hold: ClaudeSideQuestionHold,
    ) -> Result<FreeFormText<{ usize::MAX }>, DriverError> {
        let copy = copy.await.map_err(DriverError::Internal)?;
        let reply = self
            .run_copy_turn(&copy, question.clone(), &binding_id)
            .await?;
        let answered = side_question_answered(session_id, side_question_id, question, reply)?;
        let answer = answered.answer.clone();
        if purpose == SideQuestionPurpose::Person {
            let row = SessionScopedRow::SideQuestionAnswered(answered);
            self.deliver(session_id, InboundDelivery::SessionEvent { row })
                .await;
        }
        Ok(answer)
    }

    /// Reads one frame of the session's own thread on its task, after a turn Claude Code started
    /// by itself has its run: a new `system/init` or a whole `/` list sent again gives the
    /// followers the new list, the `started` of a review written for the next turn begins that
    /// review, and a `result` finishes a review running as the session's turn.
    pub(crate) async fn observe_lead_frame(
        &self,
        session_id: SessionId,
        frame_kind: &str,
        text: &str,
    ) {
        if matches!(frame_kind, "system/init" | "system/commands_changed") {
            self.send_live_list(session_id);
            return;
        }
        if ClaudeWireFrameKind::read(frame_kind) == Some(ClaudeWireFrameKind::CommandLifecycle) {
            let frame = serde_json::from_str::<Map<String, Value>>(text).unwrap_or_default();
            let Some(ClaudeCommandLifecycle::Started { command_uuid }) =
                read_claude_command_lifecycle(&frame)
            else {
                return;
            };
            let started = lock(&self.run_start.prompts).take_started_review(command_uuid);
            if let Some(target) = started {
                self.start_claimed_review(session_id, target).await;
            }
            return;
        }
        if is_claude_result_frame_kind(frame_kind) {
            self.finish_review(session_id).await;
        }
    }

    /// Forgets a session whose process is gone: its review ended with it, its followers stay.
    pub(crate) async fn forget_process(&self, session_id: SessionId) {
        self.finish_review(session_id).await;
    }

    /// Forgets a closed session's review and followers: the review finished first where
    /// `finishes_review`, else dropped unfinished, as one the daemon's stop cut.
    pub(crate) async fn forget_session(&self, session_id: SessionId, finishes_review: bool) {
        if finishes_review {
            self.finish_review(session_id).await;
        } else {
            self.lock().reviews.remove(&session_id);
        }
        self.lock().followers.forget_session(session_id);
    }

    // A review running as the session's turn ended: finished now if its start notice went, else
    // once it does.
    async fn finish_review(&self, session_id: SessionId) {
        let is_posted = {
            let mut tables = self.lock();
            match tables.reviews.get_mut(&session_id) {
                Some(review) if review.is_started_posted => {
                    tables.reviews.remove(&session_id);
                    true
                }
                Some(review) => {
                    review.has_ended = true;
                    false
                }
                None => false,
            }
        };
        if is_posted {
            self.post_notice(session_id, SessionNotice::ReviewFinished { session_id })
                .await;
        }
    }

    // Every later process of the session starts with the style, and the change is stored; answers
    // whether `get_settings` then shows the style in effect, the only ground for saying it is set.
    async fn set_output_style(
        &self,
        live: &LiveClaudeSession,
        output_style: &str,
    ) -> Result<bool, ClaudeSessionError> {
        live.channel
            .send_control_request(ClaudeControlRequest::ApplyFlagSettings {
                settings: ClaudeFlagSettings {
                    output_style: Some(output_style.to_owned()),
                    ..ClaudeFlagSettings::default()
                },
            })
            .await?;
        lock(&live.settings).output_style = Some(output_style.to_owned());
        let settings = live
            .channel
            .send_control_request(ClaudeControlRequest::GetSettings {})
            .await?;
        if let Ok(output_style) = FreeFormText::new(output_style.to_owned()) {
            let row = SessionScopedRow::OutputStyleChanged(SessionOutputStyleChangedPayload {
                session_id: live.session_id,
                output_style,
                at: WireInstant::now(),
            });
            self.deliver(live.session_id, InboundDelivery::SessionEvent { row })
                .await;
        }
        let reply = ClaudeSettingsReply::read(settings.response.as_deref());
        Ok(effective_output_style(&reply) == Some(output_style))
    }

    // Off is Claude Code's own empty advisor, never `null`, which would let the person's own
    // advisor through; every later process of the session starts with it, and the change is
    // stored. Answers what Claude Code will attach after it.
    async fn set_advisor_model(
        &self,
        live: &LiveClaudeSession,
        advisor_model: Option<&str>,
    ) -> Result<ClaudeAttachedAdvisor, ClaudeSessionError> {
        live.channel
            .send_control_request(ClaudeControlRequest::ApplyFlagSettings {
                settings: ClaudeFlagSettings {
                    advisor_model: ClaudeSessionAdvisor::of(advisor_model).setting(),
                    ..ClaudeFlagSettings::default()
                },
            })
            .await?;
        let settings = live
            .channel
            .send_control_request(ClaudeControlRequest::GetSettings {})
            .await?;
        let attached =
            read_claude_attached_advisor(&ClaudeSettingsReply::read(settings.response.as_deref()));
        {
            let mut held = lock(&live.settings);
            held.advisor = ClaudeSessionAdvisor::of(advisor_model);
            held.attached_advisor = attached.clone();
        }
        let attached_advisor_model = match &attached {
            ClaudeAttachedAdvisor::Attached { model } => {
                Some(FreeFormText::new(model.clone()).ok())
            }
            ClaudeAttachedAdvisor::Detached => Some(None),
            ClaudeAttachedAdvisor::Unreported => None,
        };
        let row = SessionScopedRow::AdvisorChanged(SessionAdvisorChangedPayload {
            session_id: live.session_id,
            advisor_model: advisor_model.and_then(|model| FreeFormText::new(model.to_owned()).ok()),
            attached_advisor_model,
            at: WireInstant::now(),
        });
        self.deliver(live.session_id, InboundDelivery::SessionEvent { row })
            .await;
        Ok(attached)
    }

    /// One turn on `copy` as far as its reach lets it act, sending `text`, the copy's own spend
    /// recorded on `binding_id` however the turn ended, through [`Self::run_recorded_turn`], so a
    /// caller that stops waiting still has it recorded. Fails as the copy's turn fails.
    pub(crate) async fn run_copy_turn(
        &self,
        copy: &ClaudeSideQuestionCopy,
        text: String,
        binding_id: &RuntimeBindingId,
    ) -> Result<ClaudeOneTurnReply, DriverError> {
        let turn = self.run_one_turn(
            copy.legs.clone(),
            copy.provider_account_id.clone(),
            Some(copy.parent_provider_session_id.clone()),
            copy.reach.clone(),
            text,
            CancellationToken::new(),
        );
        let charge = ClaudeOneTurnCharge {
            session_id: copy.legs.session_id,
            binding_id: binding_id.clone(),
            owner: MeteredUsageOwner::Session,
            provider_account_id: copy.provider_account_id.clone(),
        };
        Ok(self.run_recorded_turn(turn, charge).await?)
    }

    // Runs one unkept turn on `legs` with the session's rules, the words given as the daemon's,
    // acting as far as `reach` lets it; no process starts, so nothing is spent, where the rules
    // cannot be read. The turn owns what it reads, so it can run on a task of its own.
    fn run_one_turn(
        &self,
        legs: ClaudeSpawnBoundLegs,
        provider_account_id: ProviderAccountId,
        resume_handle: Option<String>,
        reach: ClaudeOneTurnReach,
        text: String,
        stop: CancellationToken,
    ) -> impl Future<Output = ClaudeOneTurnOutcome> + Send + 'static {
        let starts = Arc::clone(&self.starts);
        let sources = Arc::clone(&self.sources);
        let session_rules = Arc::clone(&self.session_rules);
        let in_process_tool_servers = Arc::clone(&self.in_process_tool_servers);
        let helper_count = self.helper_count.clone();
        async move {
            let session_rules =
                match read_claude_session_rules(&session_rules, legs.session_id).await {
                    Ok(session_rules) => session_rules,
                    Err(error) => {
                        return ClaudeOneTurnOutcome {
                            reply: Err(ClaudeLaunchError::Build(DriverError::Internal(error))),
                            spend: None,
                        };
                    }
                };
            let opened = match &reach {
                ClaudeOneTurnReach::Session { callback_tools, .. } => open_claude_tool_servers(
                    in_process_tool_servers.port(),
                    legs.session_id,
                    ToolServerConversation::mint(),
                    callback_tools.dispatcher(),
                ),
                ClaudeOneTurnReach::Plan | ClaudeOneTurnReach::LockedDown { .. } => Ok(None),
            };
            let in_process_servers = match opened {
                Ok(in_process_servers) => in_process_servers,
                Err(error) => {
                    return ClaudeOneTurnOutcome {
                        reply: Err(ClaudeLaunchError::Build(DriverError::Internal(Box::new(
                            error,
                        )))),
                        spend: None,
                    };
                }
            };
            // Only a copy that acts as the session loads the person's tool servers; a question's
            // copy starts none of them.
            // Another session's question runs unseen, so none of the person's hooks run in it.
            let (permission_mode, pre_approvals, config_sources, visibility) = match &reach {
                ClaudeOneTurnReach::Session {
                    permission_mode, ..
                } => (
                    *permission_mode,
                    ClaudePreApprovals::Kept,
                    Some(sources.as_ref()),
                    ClaudeRunVisibility::Seen,
                ),
                ClaudeOneTurnReach::Plan => (
                    Some(ClaudePermissionMode::Plan),
                    ClaudePreApprovals::Kept,
                    None,
                    ClaudeRunVisibility::Seen,
                ),
                ClaudeOneTurnReach::LockedDown { person_deny_rules } => (
                    Some(ClaudePermissionMode::DontAsk),
                    ClaudePreApprovals::DenyRulesOnly(person_deny_rules),
                    None,
                    ClaudeRunVisibility::Hidden { offers_tools: true },
                ),
            };
            starts
                .run_one_turn(ClaudeOneTurnRequest {
                    spawn: ClaudeSessionSpawn {
                        legs: &legs,
                        session_rules: &session_rules,
                        step_bound: None,
                        in_process_servers: in_process_servers.as_ref(),
                        path_rules: PathRules::NATIVE,
                        config_sources,
                    },
                    provider_account_id,
                    resume_handle,
                    permission_mode,
                    pre_approvals,
                    visibility,
                    text: OutboundText {
                        text,
                        origin: OutboundTextOrigin::DriverCommand,
                    },
                    stop,
                    helper_count: Some(helper_count),
                })
                .await
        }
    }

    // Delivers in order with the session's rows: in place on its own task, else through its
    // queue, else, with no process left to order it, straight to the run engine.
    async fn deliver(
        &self,
        session_id: SessionId,
        delivery: InboundDelivery<'static>,
    ) -> Option<InboundOutcome> {
        deliver_in_session_order(
            &*self.run_start.dispatch,
            &self.run_start.streams,
            session_id,
            delivery,
        )
        .await
    }

    async fn post_notice(&self, session_id: SessionId, notice: SessionNotice) {
        drop(
            self.deliver(
                session_id,
                InboundDelivery::SessionNotice {
                    session_id,
                    notice: SessionNoticePostedPayload::Notice(notice),
                },
            )
            .await,
        );
    }

    fn lock(&self) -> MutexGuard<'_, ClaudeControlTables> {
        lock(&self.tables)
    }
}

/// The legs a one-turn process of `live`'s session starts on: its own, at the level, advisor and
/// style it runs with now and at `auto_memory`, the session's `Auto memory` switch as it stands, on
/// the full id of the model it runs, in `working_directory` where one is given, its commands
/// reaching `command_channel` where given. The session's own channel stays the session process's,
/// since it admits only parties under that process, so a process given none runs its commands
/// with no channel. It reports its MCP servers on no status leg, since its servers are the
/// session's.
pub(crate) fn one_turn_legs(
    live: &LiveClaudeSession,
    working_directory: Option<std::path::PathBuf>,
    command_channel: Option<Arc<ClaudeCommandChannel>>,
    auto_memory: Option<bool>,
) -> ClaudeSpawnBoundLegs {
    let settings = lock(&live.settings).clone();
    let legs = &live.spawn_bound_legs;
    ClaudeSpawnBoundLegs {
        command_channel,
        model: claude_full_model_id(&live.initialize, &settings.running_model),
        execution_posture: settings.execution_posture,
        advisor: settings.advisor,
        output_style: settings.output_style,
        working_directory: working_directory.unwrap_or_else(|| legs.working_directory.clone()),
        on_mcp_server_status: None,
        ..legs.clone()
    }
    .at_auto_memory(auto_memory, PathRules::NATIVE)
}

/// `legs` for a process that may ask no one for a credential, a side question's copy: no command
/// channel, and a settings document whose variables fail a git or ssh question at once.
pub(crate) fn without_credential_prompts(legs: ClaudeSpawnBoundLegs) -> ClaudeSpawnBoundLegs {
    ClaudeSpawnBoundLegs {
        command_channel: None,
        can_ask_for_credentials: false,
        ..legs
    }
}

/// The full id of `model` as `declaration` offers it, since plan mode runs an alias as another
/// model; `model` as given where the build offers it under no full id.
pub(crate) fn claude_full_model_id(
    declaration: &ClaudeInitializeDeclaration,
    model: &str,
) -> String {
    declaration
        .offered_model(model)
        .and_then(|offered| offered.resolved_model.clone())
        .unwrap_or_else(|| model.to_owned())
}

// The answered payload of a side question; refused `session.sideQuestion.refused`, the refusal as
// the provider gave it in its detail, when the model refused it, and a fault when the question or
// the answer is blank, holds a NUL or passes the cap.
fn side_question_answered(
    session_id: SessionId,
    side_question_id: SideQuestionId,
    question: String,
    reply: ClaudeOneTurnReply,
) -> Result<SessionSideQuestionAnsweredPayload, DriverError> {
    if let Some(cause) = reply.refusal {
        return Err(DriverError::from(side_question_refusal(
            session_id,
            side_question_id,
            &cause,
        )));
    }
    let unstorable = |error: TextError| DriverError::Internal(Box::new(error));
    let question = FreeFormText::new(question).map_err(unstorable)?;
    let answer = FreeFormText::new(reply.text).map_err(unstorable)?;
    Ok(SessionSideQuestionAnsweredPayload {
        session_id,
        side_question_id,
        question: SideQuestionText(question),
        answer,
    })
}

// The name Claude Code's own lines give a model: the name `initialize` shows for the alias or
// full id, else the model as given.
fn display_name_of(live: &LiveClaudeSession, model: &str) -> String {
    live.initialize
        .offered_model(model)
        .and_then(|offered| offered.display_name.clone())
        .unwrap_or_else(|| model.to_owned())
}

// The line after an applied advisor change, only once Claude Code's settings name that advisor,
// or none for off, so the line never names an advisor the session will not get.
fn confirmed_advisor_line(
    live: &LiveClaudeSession,
    requested: Option<&str>,
    attached: &ClaudeAttachedAdvisor,
) -> Option<String> {
    match (requested, attached) {
        (None, ClaudeAttachedAdvisor::Detached) => Some("Advisor off.".to_owned()),
        (Some(requested), ClaudeAttachedAdvisor::Attached { model }) => {
            let requested_name = display_name_of(live, requested);
            (display_name_of(live, model) == requested_name)
                .then(|| format!("Advisor set to {requested_name}."))
        }
        (None | Some(_), _) => None,
    }
}

// The output style a `get_settings` reply says is in effect.
fn effective_output_style(reply: &ClaudeSettingsReply) -> Option<&str> {
    reply.effective.as_ref()?.get("outputStyle")?.as_str()
}
