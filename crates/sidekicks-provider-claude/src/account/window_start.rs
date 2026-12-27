//! Claude Code's smallest turn on an account: one short line to its smallest model at its lowest
//! effort with no tool and no command, in a throwaway process on the account's own credential store
//! that keeps no conversation. It starts the account's closed usage windows, and on a pasted token,
//! whose scope has no limits read, its `rate_limit_event` is the account's reading.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use futures::FutureExt;
use futures::future::BoxFuture;
use secrecy::SecretString;
use serde::Deserialize;
use serde_json::{Map, Value};
use sidekicks_contracts::provider::account::record::{ProviderAccountId, ProviderAuthMode};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::ProviderAccountFolders;
use sidekicks_provider::driver::contract::account::{
    ProviderAccountFigures, ProviderObservation, ProviderTokenLimitsLegs, ProviderWindowTurnLegs,
    WindowScope, WindowTurnAnswer, WindowTurnReceipt, WindowTurnSpend,
};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::lenient_json::read_lenient;
use sidekicks_provider::port::usage_sink::ProviderQuotaWindow;
use sidekicks_provider::pricing::quote::{row_token_sum, split_figure};
use sidekicks_provider::usage_delta_accountant::{
    UsageAxisCounts, compose_window_turn_spend, reported_cost,
};
use sidekicks_std::mutex_lock::lock;
use tokio_util::sync::CancellationToken;

use crate::DESCRIPTOR;
use crate::account::ClaudeAccountLegs;
use crate::delivery::messages::ClaudeMessageFrame;
use crate::delivery::stream::CLAUDE_LOGIN_REFUSAL;
use crate::event_normalizer::ClaudeWireFrameKind;
use crate::pricing::stated_figure;
use crate::rate_limit_windows::{WEEKLY_SCOPED, read_claude_quota_windows};
use crate::session::process::{
    CLAUDE_OUTPUT_LINE_MAX_BYTES, ClaudeLaunchToken, ClaudeProcessEnd, ClaudeProcessListener,
    ClaudeProcessOutput, ClaudeStreamFrame,
};
use crate::session::state::CLAUDE_THREAD_FRAME_ROUTER_CONFIG;
use crate::session::transport::channel::ClaudeProcessChannel;
use crate::session::transport::control::ClaudePermissionMode;
use crate::session::transport::declarations::ClaudeModelCost;
use crate::session::transport::inbound::ClaudeInboundRequestEvent;
use crate::spawn::arguments::{NO_BUILT_IN_TOOLS, NO_MCP_TOOLS};
use crate::spawn::launch::ClaudeLaunchError;
use crate::spawn::launch::control_only::{
    ClaudeShortProcess, isolated_read_arguments, strict_mcp_argument,
};
use crate::spawn::launch::initialize_reply::read_claude_initialize_declaration;
use crate::spawn::launch::one_turn::ClaudeOneTurnSpend;

/// The smallest turn's command line before its MCP flag and its line: the stream written as frames
/// so its `rate_limit_event` and `result` can be read, the model's lowest effort, no conversation
/// kept, and every MCP tool denied, since `--tools` reaches only the built-in ones and an
/// administrator's MCP file loads its servers whatever the flag.
pub(super) const CLAUDE_WINDOW_TURN_ARGUMENTS: [&str; 12] = {
    let [tools, none] = NO_BUILT_IN_TOOLS;
    let [disallowed, all_mcp] = NO_MCP_TOOLS;
    [
        "-p",
        "--output-format",
        "stream-json",
        "--verbose",
        tools,
        none,
        "--system-prompt",
        "Reply with ok.",
        disallowed,
        all_mcp,
        "--disable-slash-commands",
        "--no-session-persistence",
    ]
};

/// The one line the smallest turn sends, given on the command line.
pub(super) const CLAUDE_WINDOW_TURN_LINE: &str = "ok";

/// The data folder's folder of the smallest turns' own configuration folders, one per turn.
const CLAUDE_WINDOW_TURN_FOLDER: [&str; 2] = ["claude", "window-start"];

// Read the one turn directly on the output reader. A confirmed result belongs to
// the original payer even when later verification rejects the reported windows.
struct SmallestTurn {
    receipt: WindowTurnReceipt,
    model_id: Mutex<Option<String>>,
    is_token: bool,
    scoped_model: Option<String>,
    windows: Mutex<Vec<ProviderQuotaWindow>>,
    messages: Mutex<ClaudeOneTurnSpend>,
    overflow: CancellationToken,
}

// A disconnected reader or a canceled reap may leave only the lead's message
// counts. Publish them before the observer samples the receipt.
struct MessageFallback<'a>(&'a SmallestTurn);

impl Drop for MessageFallback<'_> {
    fn drop(&mut self) {
        if self.0.receipt.answer().is_none() {
            self.0.confirm_spend(&[], UsageAxisCounts::default());
        }
    }
}

// Keep measured requests separate even when the result gives one price for their
// model. Each can have its own speed, region and cache lifetime.
#[derive(Default)]
struct WindowModel {
    rows: Vec<WindowTurnSpend>,
    measured: UsageAxisCounts,
    searches: u64,
}

impl WindowModel {
    // The result can cover additional calls that sent no assistant message.
    fn settle(
        mut self,
        entry: &ClaudeModelCost,
        stated: UsageAxisCounts,
        spend: &mut Vec<WindowTurnSpend>,
    ) {
        let cost =
            stated_figure(entry).and_then(|figure| reported_cost(DESCRIPTOR.provider_id(), figure));
        let unseen = stated.uncovered_by(self.measured);
        let searches = entry
            .web_search_requests
            .and_then(|count| count.checked_sub(self.searches))
            .filter(|count| *count > 0);
        if unseen.has_usage()
            || searches.is_some()
            || (self.rows.is_empty() && cost.is_some_and(|amount| amount.0.get() > 0))
        {
            let mut extra = compose_window_turn_spend(
                DESCRIPTOR.provider_id(),
                Some(entry.model_id.clone()),
                None,
                unseen,
            );
            extra.processing_region = self
                .rows
                .last()
                .and_then(|row| row.processing_region.clone());
            extra.web_search_requests = searches.and_then(SafeInt::new);
            self.rows.push(extra);
        }
        for row in &mut self.rows {
            row.pricing_model_id.clone_from(&entry.pricing_model_id);
        }
        if let Some(cost) = cost {
            let weights: Vec<_> = self
                .rows
                .iter()
                .map(|row| {
                    row_token_sum(&[
                        row.input_tokens,
                        row.output_tokens,
                        row.cache_read_tokens,
                        row.cache_write_tokens,
                        row.reasoning_tokens,
                    ])
                })
                .collect();
            for (row, share) in self.rows.iter_mut().zip(split_figure(cost, &weights)) {
                row.reported_cost = Some(share);
            }
        }
        spend.extend(self.rows);
    }
}

impl SmallestTurn {
    // Prefer the message's exact request, then any additional usage the per-model result
    // reports. Without model figures this one-turn process's total can fill a gap.
    fn confirm_spend(&self, costs: &[ClaudeModelCost], usage: UsageAxisCounts) {
        let messages = std::mem::take(&mut lock(&self.messages).messages);
        let mut by_model: HashMap<_, _> = costs
            .iter()
            .map(|entry| (&entry.model_id, WindowModel::default()))
            .collect();
        let mut spend = Vec::new();
        let mut streamed = UsageAxisCounts::default();
        for message in messages {
            let request = message.request;
            let searches = request.web_search_requests.unwrap_or(0);
            if !message.counts.has_usage()
                && searches == 0
                && request.cache_write_extended_tokens.unwrap_or(0) == 0
            {
                continue;
            }
            let mut row = compose_window_turn_spend(
                DESCRIPTOR.provider_id(),
                request.model_id,
                request.speed,
                message.counts,
            );
            row.processing_region = request.processing_region;
            row.cache_write_extended_tokens =
                request.cache_write_extended_tokens.and_then(SafeInt::new);
            row.web_search_requests = request.web_search_requests.and_then(SafeInt::new);
            if let Some(model) = row.model_id.as_ref().and_then(|id| by_model.get_mut(id)) {
                model.measured = model.measured.added(message.counts);
                model.searches = model.searches.saturating_add(searches);
                model.rows.push(row);
            } else if costs.is_empty() || row.model_id.is_some() {
                streamed = streamed.added(message.counts);
                spend.push(row);
            }
        }
        let is_only_model = by_model.len() == 1 && spend.is_empty();
        for entry in costs {
            let Some(model) = by_model.remove(&entry.model_id) else {
                continue;
            };
            let stated = if is_only_model && !entry.counts.has_usage() {
                usage
            } else {
                entry.counts
            };
            model.settle(entry, stated, &mut spend);
        }
        if costs.is_empty() || spend.is_empty() {
            let remaining = usage.uncovered_by(streamed);
            if remaining.has_usage() {
                spend.push(self.initial_spend(remaining));
            }
        }
        if !spend.is_empty() {
            self.receipt.confirm(WindowTurnAnswer::Spent(spend));
        }
    }

    fn initial_spend(&self, counts: UsageAxisCounts) -> WindowTurnSpend {
        let model_id = lock(&self.model_id)
            .take()
            .and_then(|model_id| FreeFormText::new(model_id).ok());
        compose_window_turn_spend(DESCRIPTOR.provider_id(), model_id, None, counts)
    }
}

// The members of the `system/init` frame the turn reads.
#[derive(Deserialize)]
struct InitFrame {
    #[serde(default)]
    model: Option<String>,
}

// The member of a lead `result` frame that says the turn ended in an error.
#[derive(Deserialize)]
struct ResultFrame {
    #[serde(default, deserialize_with = "read_lenient")]
    is_error: Option<bool>,
}

// Only ordinary model aliases are candidates. A new display name alone
// cannot authorize use of a model with separate usage-credit consent.
const WINDOW_MODELS: [&str; 3] = ["haiku", "sonnet", "opus"];

impl ProviderWindowTurnLegs for ClaudeAccountLegs {
    fn window_scope(&self, auth: Option<ProviderAuthMode>, limit_id: &str) -> Option<WindowScope> {
        if !matches!(
            auth,
            Some(ProviderAuthMode::OauthSubscription | ProviderAuthMode::OauthToken)
        ) {
            return None;
        }
        match limit_id {
            "session" | "weekly_all" => Some(WindowScope::Account),
            scoped => {
                let display = scoped.strip_prefix(WEEKLY_SCOPED)?.strip_prefix(':')?;
                WINDOW_MODELS
                    .into_iter()
                    .find(|model| model.eq_ignore_ascii_case(display))
                    .map(|_| WindowScope::Model(display.to_owned()))
            }
        }
    }

    fn start_window(
        &self,
        provider_account_id: ProviderAccountId,
        folders: ProviderAccountFolders,
        _auth_mode: Option<ProviderAuthMode>,
        receipt: WindowTurnReceipt,
    ) -> BoxFuture<'_, Result<Vec<ProviderQuotaWindow>, DriverError>> {
        async move {
            run_claude_smallest_turn(self, &provider_account_id, &folders, None, receipt).await
        }
        .boxed()
    }
}

impl ProviderTokenLimitsLegs for ClaudeAccountLegs {
    fn read_token_limits<'call>(
        &'call self,
        provider_account_id: &'call ProviderAccountId,
        folders: &'call ProviderAccountFolders,
        token: &'call SecretString,
        receipt: WindowTurnReceipt,
    ) -> BoxFuture<'call, Result<ProviderObservation, DriverError>> {
        async move {
            let windows = run_claude_smallest_turn(
                self,
                provider_account_id,
                folders,
                Some(token.clone()),
                receipt.clone(),
            )
            .await?;
            Ok(if receipt.token_refused() {
                ProviderObservation::SignInGone { reason: None }
            } else if windows.is_empty() {
                ProviderObservation::Unanswered
            } else {
                ProviderObservation::Figures(ProviderAccountFigures {
                    windows,
                    ..ProviderAccountFigures::default()
                })
            })
        }
        .boxed()
    }
}

// Runs the smallest turn in a configuration folder of its own over the account's store, in the
// daemon's empty folder, under the account's name so the launcher hands a token account its
// token where `token` is `None`.
async fn run_claude_smallest_turn(
    legs: &ClaudeAccountLegs,
    provider_account_id: &ProviderAccountId,
    folders: &ProviderAccountFolders,
    token: Option<SecretString>,
    receipt: WindowTurnReceipt,
) -> Result<Vec<ProviderQuotaWindow>, DriverError> {
    legs.read_on_account_store(
        folders,
        &CLAUDE_WINDOW_TURN_FOLDER,
        async |executable, selection| {
            let (working_folder, managed) = legs.launcher.prepare_control_read(executable).await?;
            // Read the available models on the exact credential, before handing
            // over the prompt. This control request sends no model turn.
            let read = ClaudeShortProcess::start(
                &legs.launcher,
                executable,
                isolated_read_arguments(managed, None),
                working_folder.clone(),
                Some(provider_account_id.clone()),
                Some(ClaudeLaunchToken::for_probe(
                    selection.clone(),
                    token.clone(),
                )),
                None,
            )
            .await?;
            let reply = read.initialize().await;
            read.close().await;
            let catalog = read_claude_initialize_declaration(reply?.as_deref());
            let candidates: Vec<_> = WINDOW_MODELS
                .into_iter()
                .filter(|alias| match receipt.scope() {
                    WindowScope::Account => true,
                    WindowScope::Model(required) => required.eq_ignore_ascii_case(alias),
                })
                .filter_map(|alias| {
                    let offered = catalog.offered_model(alias)?;
                    let resolved = offered.resolved_model.as_deref()?;
                    if !resolved.starts_with(&format!("claude-{alias}-")) {
                        return None;
                    }
                    Some((
                        alias,
                        resolved,
                        offered.effort_levels.as_ref()?.first()?.as_str(),
                    ))
                })
                .collect();
            let priced = if let Some(prices) = legs.ports.price_list.port() {
                let ids: Vec<_> = candidates.iter().map(|(_, id, _)| *id).collect();
                prices.mark_in_use(&ids).await;
                prices.table().lowest_price(&candidates, |(_, id, _)| *id)
            } else {
                None
            };
            let Some(&(_, model, effort)) = priced.or_else(|| {
                candidates.iter().find(|(alias, _, _)| {
                    *alias == "haiku" || matches!(receipt.scope(), WindowScope::Model(_))
                })
            }) else {
                if matches!(receipt.scope(), WindowScope::Model(_)) {
                    receipt.decline_model();
                }
                return Err(DriverError::Internal(
                    "Claude Code did not offer a low-cost model for this window.".into(),
                ));
            };
            let mut arguments: Vec<String> = CLAUDE_WINDOW_TURN_ARGUMENTS
                .into_iter()
                .map(str::to_owned)
                .collect();
            arguments.extend(["--model", model, "--effort", effort].map(str::to_owned));
            if let Some(flag) = strict_mcp_argument(managed) {
                arguments.push(flag.to_owned());
            }
            arguments.push(CLAUDE_WINDOW_TURN_LINE.to_owned());
            let scoped_model = match receipt.scope() {
                WindowScope::Model(display) => Some(display.clone()),
                WindowScope::Account if token.is_none() => legs
                    .quota_generation(provider_account_id)
                    .await
                    .and_then(|generation| {
                        legs.usage_probe_models
                            .model_of(provider_account_id, generation)
                    }),
                WindowScope::Account => None,
            };
            let turn = Arc::new(SmallestTurn {
                receipt,
                model_id: Mutex::default(),
                is_token: token.is_some(),
                scoped_model,
                windows: Mutex::default(),
                messages: Mutex::default(),
                overflow: CancellationToken::new(),
            });
            let launch = ClaudeShortProcess::compose_launch(
                executable,
                arguments,
                working_folder,
                Some(provider_account_id.clone()),
                Some(
                    ClaudeLaunchToken::for_probe(selection, token)
                        .with_window(turn.receipt.clone()),
                ),
                None,
                ClaudePermissionMode::Default,
            );
            let deadline = turn.receipt.deadline();
            let _fallback = MessageFallback(&turn);
            let process =
                tokio::time::timeout_at(deadline, legs.launcher.start(launch, turn.clone(), None))
                    .await
                    .map_err(crate::lifecycle::internal)??;
            // The line given on the command line waits for the end of piped input.
            // Exit is published only after the output reader has finished.
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            tokio::select! {
                () = process.stop(remaining, None) => {}
                () = turn.overflow.cancelled() => process.terminate().await,
            }
            if turn.overflow.is_cancelled() {
                return Err(DriverError::Internal(
                    "the smallest turn exceeded its message usage limit".into(),
                ));
            }
            // The final assistant error outranks earlier quota events. The listener
            // and its message fallback settle any reported usage independently.
            if turn.receipt.token_refused() {
                return Ok(Vec::new());
            }
            if turn.receipt.answer().is_none() {
                return Err(ClaudeLaunchError::Unanswered {
                    what: "the smallest turn".to_owned(),
                }
                .into());
            }
            Ok(std::mem::take(&mut *lock(&turn.windows)))
        },
    )
    .await
}

impl ClaudeProcessListener for SmallestTurn {
    fn output(&self) -> ClaudeProcessOutput {
        ClaudeProcessOutput::Frames
    }

    fn take_frame(&self, frame: ClaudeStreamFrame) {
        if frame.observation.subagent_id.is_some() {
            return;
        }
        let kind = ClaudeWireFrameKind::read(&frame.observation.frame_kind);
        if self.is_token
            && kind == Some(ClaudeWireFrameKind::Assistant)
            && let Ok(message) = serde_json::from_str::<ClaudeMessageFrame>(&frame.text)
            && message.error() == Some(CLAUDE_LOGIN_REFUSAL)
        {
            // A terminal assistant refusal is distinct from a system retry. Capture
            // it before reading any usage on the same message or waiting for exit.
            self.receipt.confirm_token_refusal();
        }
        if let Some(message) = &frame.observation.message_usage {
            // Repeated blocks raise a message's counts. Bound both the number
            // of distinct messages and the bytes retained for their IDs.
            let mut usage = lock(&self.messages);
            let kept = &usage.messages;
            if !kept
                .iter()
                .any(|entry| entry.message_id == message.message_id)
                && (kept.len() >= CLAUDE_THREAD_FRAME_ROUTER_CONFIG.max_pending_hold_frames
                    || kept
                        .iter()
                        .map(|entry| entry.message_id.len())
                        .sum::<usize>()
                        + message.message_id.len()
                        > CLAUDE_OUTPUT_LINE_MAX_BYTES)
            {
                self.overflow.cancel();
            } else {
                usage.read_frame(&frame.observation);
            }
            return;
        }
        match kind {
            Some(ClaudeWireFrameKind::SystemInit) => {
                *lock(&self.model_id) = serde_json::from_str::<InitFrame>(&frame.text)
                    .ok()
                    .and_then(|init| init.model)
                    .filter(|model| !model.is_empty());
            }
            Some(ClaudeWireFrameKind::RateLimitEvent) => {
                let Ok(members) = serde_json::from_str::<Map<String, Value>>(&frame.text) else {
                    return;
                };
                let windows = read_claude_quota_windows(&members, self.scoped_model.as_deref());
                let mut held = lock(&self.windows);
                for window in windows {
                    held.retain(|prior| prior.limit_id != window.limit_id);
                    held.push(window);
                }
            }
            Some(kind) if kind.is_result() && self.receipt.answer().is_none() => {
                let is_error = serde_json::from_str::<ResultFrame>(&frame.text)
                    .ok()
                    .and_then(|result| result.is_error)
                    == Some(true);
                let usage = frame
                    .observation
                    .cumulative_usage
                    .as_ref()
                    .map_or_default(|usage| usage.cumulative);
                let costs = frame.observation.model_costs.as_deref().unwrap_or_default();
                self.confirm_spend(costs, usage);
                if self.receipt.answer().is_some() {
                    return;
                }
                // With no spend, only an explicit success confirms a turn.
                let answer = if is_error
                    || self.receipt.token_refused()
                    || !matches!(kind, ClaudeWireFrameKind::ResultSuccess)
                {
                    WindowTurnAnswer::Refused
                } else {
                    WindowTurnAnswer::Spent(vec![self.initial_spend(usage)])
                };
                self.receipt.confirm(answer);
            }
            Some(_) | None => {}
        }
    }

    // A process given its line on the command line asks nothing on its input.
    fn take_request(&self, _event: ClaudeInboundRequestEvent) {}

    fn take_exit(&self, _end: ClaudeProcessEnd) {}

    fn is_turn_ending(&self, _frame: &ClaudeStreamFrame) -> bool {
        true
    }
}

#[cfg(test)]
mod tests;
