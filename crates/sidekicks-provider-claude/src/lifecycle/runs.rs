//! A run on Claude Code: its start, the answer to a plan's verdict, the session goal's send, the
//! context compaction, and the command list and the agents the session offers, a live session's as
//! its process declared them and a resting one's read afresh, and the names its tools are delivered
//! under.

use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::provider::driver::commands::{
    ProviderCommandBinding, ProviderCommandBindingGroup,
};
use sidekicks_contracts::provider::driver::compaction::CompactionAnswer;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::agent_run::report_initial_goal;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::known_names::{
    KnownNamesParams, ProviderAgent, ProviderKnownNames,
};
use sidekicks_provider::driver::contract::params_and_results::{
    CompactContextParams, ListProviderCommandsParams, RunOpeningItem, StartRunParams,
};
use sidekicks_provider::driver::contract::plan_verdict::{
    AnswerPlanParams, BuildAuthority, PlanVerdict, PlanVerdictAnswer,
    answer_plan_holding_no_request,
};
use sidekicks_provider::driver::error_causes::session_process_unavailable;
use sidekicks_provider::driver::session_control::{
    DriverGoalResult, SessionGoalAction, SessionGoalParams, SessionGoalTarget, SubagentDefinition,
};
use sidekicks_provider::outbound_text::OutboundText;

use super::ClaudeDriver;
use crate::compaction::compact_claude_context;
use crate::session::context_reading::read_claude_delivered_tool_names;
use crate::session::state::LiveClaudeSession;
use crate::spawn::launch::control_only::read_claude_context_usage;

impl ClaudeDriver {
    /// Starts one run's turn on the session's live process: a message's words as typed with its
    /// files, or Claude Code's own review of the changes the item names. A process started with
    /// another step bound than the session's, or owing the relaunch its launch-held rules wait for,
    /// is relaunched on its conversation first. Applies any changes to the live model, effort,
    /// speed and options before sending the turn. Fails if the relaunch, apply or start fails.
    pub(crate) async fn start_run(&self, params: StartRunParams) -> Result<(), DriverError> {
        let parts = self.run_parts(params.run_id)?;
        let session_id = params.opening.session_id;
        if let Some(live) = parts.slots().live_session(session_id) {
            if live.agent_id != params.opening.agent_id {
                return Err(session_process_unavailable(session_id).into());
            }
            let started_bound = parts
                .establishment
                .streams
                .get(session_id)
                .map(|stream| stream.step_bound());
            if started_bound.is_some_and(|started| started != params.step_bound) {
                parts.restarts.relaunch_for_start_change(&live).await?;
            } else {
                parts.restarts.relaunch_owed_before_turn(session_id).await?;
            }
        }
        match &params.opening.item {
            RunOpeningItem::Message {
                content,
                attachments,
                ..
            } => {
                let text = OutboundText {
                    text: content.as_str().to_owned(),
                    origin: params.origin,
                };
                parts.run_start.start_run(&params, &text, attachments).await
            }
            RunOpeningItem::Review { target } => {
                parts
                    .session_controls
                    .start_queued_review(&params, *target)
                    .await
            }
        }?;
        if let Some(goal) = self.agents.take_goal(params.run_id) {
            let result = self
                .send_goal(SessionGoalParams {
                    target: SessionGoalTarget {
                        session_id,
                        independent_agent: Some(params.opening.agent_id),
                    },
                    action: SessionGoalAction::Set {
                        text: goal,
                        is_saved: true,
                    },
                })
                .await;
            report_initial_goal(parts.run_start.dispatch.as_ref(), session_id, result).await;
        }
        Ok(())
    }

    /// Answers the person's verdict on a plan: the request Claude Code holds open for it with the
    /// verdict's answer, `NotHeld` once it was answered or withdrawn, and a plan holding no request
    /// as every provider answers one. Fails `NoLiveSession` for a held request no live process
    /// serves, and as the answer's write or the mode move fails.
    pub(crate) async fn answer_plan(
        &self,
        params: AnswerPlanParams,
    ) -> Result<PlanVerdictAnswer, DriverError> {
        if !params.holds_request {
            return answer_plan_holding_no_request(self, params).await;
        }
        let independent = self.agents.find(|parts| {
            parts
                .run_controls
                .requests
                .held_plan_request(params.session_id, params.plan_id)
                .is_some()
        });
        let parts = match independent.as_ref() {
            Some(parts) => parts,
            None => self.parts()?,
        };
        let requests = &parts.run_controls.requests;
        let Some((request_id, admission)) =
            requests.held_plan_request(params.session_id, params.plan_id)
        else {
            return Ok(PlanVerdictAnswer::NotHeld {});
        };
        let live = parts.run_start.live_session(params.session_id)?;
        if let PlanVerdict::Build { authority } = &params.verdict
            && matches!(authority, BuildAuthority::HeldAgent(_)) != independent.is_some()
        {
            return Err(session_process_unavailable(params.session_id).into());
        }
        requests
            .answer_held_plan(&live, &request_id, admission, params.verdict)
            .await
    }

    /// Compacts the live session's conversation with Claude Code's own `/compact`, after the
    /// relaunch its launch-held rules owe where it is due. Fails, nothing sent, with the
    /// provider-neutral process-unavailable refusal while the session has no live process or no
    /// stream of it, and `DriverError::SessionTurnInFlight` while a turn of the session is held or
    /// its last `/compact` is still outstanding; fails as the relaunch fails.
    pub(crate) async fn compact_context(
        &self,
        params: CompactContextParams,
    ) -> Result<CompactionAnswer, DriverError> {
        let parts = self.parts()?;
        let session_id = params.session_id;
        let mut live = parts
            .run_start
            .live_session(session_id)
            .map_err(|error| session_process_unavailable(session_id).with_source(error))?;
        if parts.restarts.relaunch_owed_before_turn(session_id).await? {
            live = parts
                .run_start
                .live_session(session_id)
                .map_err(|error| session_process_unavailable(session_id).with_source(error))?;
        }
        compact_claude_context(
            &live,
            &parts.run_start,
            &parts.restarts,
            &self.pending_compactions,
            params.run_id,
        )
        .await
    }

    /// Answers once the session's turn changes after this call, as the routes count it: a hold
    /// taken or let go, a run's end written, or the session's own `/compact` settled; a session
    /// whose turn nothing kept yet is kept from this call, so its first change answers. A driver
    /// not running holds no turn to change, so it never answers.
    pub(crate) fn when_turn_changes(&self, session_id: SessionId) -> BoxFuture<'static, ()> {
        let Ok(parts) = self.parts() else {
            return futures::future::pending().boxed();
        };
        let routes = Arc::clone(&parts.run_start.routes);
        let mark = routes.follow_turn_mark(session_id);
        async move {
            // No deadline: the change itself is the only wake.
            routes
                .when_turn_changed_after(session_id, mark, Duration::MAX)
                .await;
        }
        .boxed()
    }

    /// The session's commands, as one group carrying the params' run and binding: a live session's
    /// as its process declared them, once any restart in flight settles; a resting session's from a
    /// process that keeps nothing, started in the folder its runs work in on the binding's account,
    /// which concurrent reads of the session on that account share and none keeps. Fails as the
    /// live list fails, as the folder or the account's environment cannot be read, and as a
    /// session's start fails where the read fails.
    pub(crate) async fn list_provider_commands(
        &self,
        params: ListProviderCommandsParams,
    ) -> Result<ProviderCommandBindingGroup, DriverError> {
        let (group, _agents, _live) = self
            .read_listing(params.session_id, params.binding, params.run_id, None, &[])
            .await?;
        Ok(group)
    }

    /// Every name the session knows on Claude Code: the entries `list_provider_commands` lists,
    /// the agents the process offers and the names its tool-server tools are delivered under. A
    /// live session's agents are as its `initialize` reply declared them, and its tool names are
    /// read from its process with one `get_context_usage` (`mcpTools`); a resting session's come
    /// from the one process its command list starts, offered the params' helpers, which loads no
    /// tool server, so it reports no tool names. Fails as `list_provider_commands` fails and as the
    /// live context read fails; a build that refuses that read reports no tool names.
    pub(crate) async fn list_known_names(
        &self,
        params: KnownNamesParams,
    ) -> Result<ProviderKnownNames, DriverError> {
        let (group, agents, live) = self
            .read_listing(
                params.session_id,
                params.binding,
                None,
                params.independent_agent,
                &params.subagent_definitions,
            )
            .await?;
        let tool_names = match live {
            Some(live) => {
                let usage = read_claude_context_usage(&*live.channel).await?;
                read_claude_delivered_tool_names(usage.as_deref())
            }
            None => Vec::new(),
        };
        Ok(ProviderKnownNames {
            entries: group.entries,
            agents,
            tool_names,
        })
    }

    // The session's command group with `run_id` and `binding`, the agents it offers, and its live
    // process where one runs: a live session's as its process declared them, once any restart in
    // flight settles; a resting session's from one process that keeps nothing, offered `offered`
    // as its agents, which concurrent reads offering the same helpers share and none keeps.
    async fn read_listing(
        &self,
        session_id: SessionId,
        binding: ProviderCommandBinding,
        run_id: Option<RunId>,
        independent: Option<AgentId>,
        offered: &[SubagentDefinition],
    ) -> Result<
        (
            ProviderCommandBindingGroup,
            Vec<ProviderAgent>,
            Option<Arc<LiveClaudeSession>>,
        ),
        DriverError,
    > {
        let parts = self.parts()?;
        let mut resting = None;
        loop {
            let source = match independent {
                Some(agent) => self
                    .agents
                    .live(agent)
                    .filter(|(id, _)| *id == session_id)
                    .map(|(_, parts)| parts),
                None => Some(Arc::clone(parts)),
            };
            if let Some(source) = source
                && let Some(live) = source.slots().live_after_transitions(session_id).await
                && let Some((payer, admission)) = live.account.admission()
                && payer == binding.provider_account_id
            {
                let group = live.command_group(run_id, Some(&payer))?;
                if source.run_start.is_live(&live) && admission.strong_count() > 0 {
                    let agents = live.initialize.agents.clone();
                    return Ok((group, agents, Some(live)));
                }
            }
            // Recheck the live slot after the short read, even when that read failed.
            if let Some(read) = resting {
                let (group, agents) = read?;
                return Ok((group, agents, None));
            }
            resting = Some(
                parts
                    .resting_listings
                    .read(session_id, binding.clone(), run_id, offered)
                    .await,
            );
        }
    }

    /// Sends a goal command to the selected conversation. Only the lead can open a
    /// resting session for the command.
    pub(crate) async fn send_goal(
        &self,
        params: SessionGoalParams,
    ) -> Result<DriverGoalResult, DriverError> {
        let SessionGoalParams { target, action } = params;
        let session_id = target.session_id;
        let parts = self.agents.goal_conversation(target, self.parts()?)?;
        let live = parts.run_start.slots.live_session(session_id);
        if let Some(agent) = target.independent_agent
            && live
                .as_ref()
                .is_none_or(|session| session.agent_id != agent)
        {
            return Err(session_process_unavailable(session_id).into());
        }
        parts
            .goals
            .send(target, live.as_deref(), &parts.run_controls, action)
            .await
    }
}
