//! Claude Code's runs, plan verdicts, goals, compaction and command lists.
//! A crossing plan reads only the writer's own declarations.

use std::sync::{Arc, Weak};
use std::time::Duration;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::commands::ProviderCommandBindingGroup;
use sidekicks_contracts::provider::driver::compaction::CompactionAnswer;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::agent_run::report_initial_goal;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::known_names::{
    DeliveredTool, KnownNamesParams, ProviderKnownNames,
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
    DriverGoalResult, SessionGoalAction, SessionGoalParams, SessionGoalTarget,
};
use sidekicks_provider::driver::session_messages::TerminalSessionQueries as _;
use sidekicks_provider::outbound_text::OutboundText;

use super::{ClaudeDriver, ClaudeSessionParts};
use crate::compaction::compact_claude_context;
use crate::goals::ClaudeGoalCommand;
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
                    selected: None,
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
        let current = || match params.independent_agent {
            Some(agent) => self
                .agents
                .command_writer(params.session_id, agent, &params.binding_id)
                .ok_or_else(|| DriverError::from(session_process_unavailable(params.session_id))),
            None => self.parts().cloned(),
        };
        let parts = current()?;
        let mut resting = None;
        loop {
            if let Some((live, admission)) = listing_process(
                &parts,
                params.session_id,
                &params.binding.provider_account_id,
            )
            .await
            {
                let group =
                    live.command_group(params.run_id, Some(&params.binding.provider_account_id));
                if parts.run_start.is_live(&live)
                    && admission.strong_count() > 0
                    && params
                        .independent_agent
                        .is_none_or(|agent| live.agent_id == agent)
                    && Arc::ptr_eq(&parts, &current()?)
                {
                    return Ok(group?);
                }
            }
            // The resting reader opens a lead's palette in the session folder.
            if params.independent_agent.is_some() {
                return Err(session_process_unavailable(params.session_id).into());
            }
            // Recheck the live slot after the short read, even when that read failed.
            if let Some(read) = resting {
                return read;
            }
            resting = Some(
                parts
                    .resting_listings
                    .read(params.session_id, params.binding.clone(), params.run_id)
                    .await,
            );
        }
    }

    /// Uses the writer's declarations and its latest tool list. At rest only retained names
    /// and native definitions are available. Propagates a failed read on the same live process.
    pub(crate) async fn list_known_names(
        &self,
        params: KnownNamesParams,
    ) -> Result<ProviderKnownNames, DriverError> {
        let mut known = ProviderKnownNames::from_definitions(params.subagent_definitions);
        let session_id = params.session_id;
        let account = &params.binding.provider_account_id;
        let current_parts = || match params.independent_agent {
            Some(agent) => self
                .agents
                .command_writer(session_id, agent, &params.writer_binding),
            None => self.composed_parts().cloned(),
        };
        let Some(parts) = current_parts() else {
            return Ok(known);
        };
        let reads = &parts.establishment.inspector_reads;
        let process = listing_process(&parts, session_id, account).await;
        let still_writing = || current_parts().is_some_and(|now| Arc::ptr_eq(&now, &parts));
        if !still_writing() {
            return Ok(known);
        }
        if let Some((live, admission)) = &process {
            if params
                .independent_agent
                .is_some_and(|agent| agent != live.agent_id)
                || !live.account.is_launched_on(account)
            {
                return Ok(known);
            }
            let _turn = live.compaction_changes.lock().await;
            let current =
                || still_writing() && parts.run_start.is_live(live) && admission.strong_count() > 0;
            if !current() {
                return Ok(known);
            }
            let usage = read_claude_context_usage(&*live.channel).await;
            let group = live.command_group(None, Some(account));
            if !current() {
                return Ok(known);
            }
            let names = read_claude_delivered_tool_names(usage?.as_deref());
            reads.keep_context(live, None, names);
            known.entries = group?.entries;
            known.agents.clone_from(&live.initialize.agents);
        }
        known.tools = reads
            .kept_tool_names(
                session_id,
                account,
                process.map(|(live, _)| live.process_identity),
            )
            .into_iter()
            .map(|name| DeliveredTool {
                name,
                description: None,
            })
            .collect();
        Ok(known)
    }

    /// Sends a goal command to the selected conversation. Only the lead can open a
    /// resting session for the command.
    pub(crate) async fn send_goal(
        &self,
        params: SessionGoalParams,
    ) -> Result<DriverGoalResult, DriverError> {
        let SessionGoalParams {
            target,
            action,
            selected,
        } = params;
        let session_id = target.session_id;
        let parts = self.agents.goal_conversation(target, self.parts()?)?;
        let live = parts.run_start.slots.live_session(session_id);
        let selected = match selected {
            Some(leg) => {
                let home = self
                    .conversation_home(&leg)
                    .ok_or_else(|| session_process_unavailable(session_id))?;
                Some((leg, home))
            }
            None => None,
        };
        let command = ClaudeGoalCommand { target, selected };
        if (target.independent_agent.is_some() || command.selected.is_some())
            && live
                .as_ref()
                .is_none_or(|session| !command.addresses(session))
        {
            return Err(session_process_unavailable(session_id).into());
        }
        parts
            .goals
            .send(command, live.as_deref(), &parts.run_controls, action)
            .await
    }
}

async fn listing_process(
    parts: &ClaudeSessionParts,
    session_id: SessionId,
    account: &ProviderAccountId,
) -> Option<(Arc<LiveClaudeSession>, Weak<()>)> {
    let live = parts.slots().live_after_transitions(session_id).await?;
    let (payer, admission) = live.account.admission()?;
    (payer == *account).then_some((live, admission))
}
