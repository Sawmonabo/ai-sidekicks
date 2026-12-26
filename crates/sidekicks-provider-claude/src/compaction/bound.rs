//! The one mapping from a compaction bound, a percent of the session model's window, onto Claude
//! Code's own pair of keys. Claude Code compacts at its window less the reply reserve and a
//! constant, so the window key for a point is the point plus both; it raises a window key below
//! its smallest window to that window, so a lower point is reached only through the percentage
//! key, a percent of that window less the reply reserve, which never raises the point. The pair is
//! set on a process as it starts and again when it moves to another model.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::error::Error;

use serde_json::value::RawValue;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_provider::driver::context_window::{CompactionSetting, share_percent};
use sidekicks_provider::driver::diagnostics::DriverDiagnosticKind;
use sidekicks_std::mutex_lock::lock;

use crate::session::context_reading::{
    read_claude_compaction_figures, request_claude_context_usage,
};
use crate::session::errors::record_unheard_claude_failure;
use crate::session::establishment::figures::ClaudeHeldFigures;
use crate::session::reply_reserve::{
    CLAUDE_AUTO_COMPACT_PERCENT_KEY, CLAUDE_AUTO_COMPACT_WINDOW_KEY,
    CLAUDE_LARGEST_COMPACT_WINDOW_TOKENS, CLAUDE_SMALLEST_COMPACT_WINDOW_TOKENS,
    ClaudeReplyReserve,
};
use crate::session::state::LiveClaudeSession;
use crate::session::transport::channel::ClaudeProcessChannel;
use crate::session::transport::control::{ClaudeControlRequest, ClaudeFlagSettings};
use crate::session::transport::spawn_legs::ClaudeSpawnBoundLegs;
use crate::spawn::launch::figures::compose_environment_patch;

/// The process a bound is set on: its channel, the `env` of the settings document it started
/// with, which every `env` patch carries over, and the legs it was started on.
pub(crate) struct ClaudeCompactionProcess<'a> {
    /// The process.
    pub(crate) channel: &'a dyn ClaudeProcessChannel,
    /// The settings document's `env`.
    pub(crate) document_environment: &'a BTreeMap<Cow<'static, str>, String>,
    /// The legs it was started on.
    pub(crate) legs: &'a ClaudeSpawnBoundLegs,
    /// The uncapped summary already requested to learn a new process's model.
    pub(crate) opening_usage: Option<&'a RawValue>,
}

/// The chosen setting and the figures Claude Code reported before taking our window cap.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ClaudeCompaction {
    /// What to apply on a fork or restart.
    pub(crate) setting: Option<CompactionSetting>,
    /// Uncapped model figures, valid until the process changes model.
    pub(crate) figures: Option<ClaudeCompactionFigures>,
    keys: ClaudeCompactionKeys,
}

/// The figures a bound is mapped on, each read from Claude Code for the session's model.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ClaudeCompactionFigures {
    /// The model's whole window, in tokens.
    pub(crate) window_tokens: u64,
    /// The point Claude Code compacts at on its own on that window, the top stop, in tokens.
    pub(crate) own_point_tokens: u64,
    /// The bottom stop, in percent of the window, where the session's fixed start was read.
    pub(crate) bottom_stop_percent: Option<f64>,
    /// Whether Claude Code's context report gives the model's compaction source as `auto`, so the
    /// model compacts early only with the window key set.
    pub(crate) is_auto_source: bool,
    /// The reply reserve, in tokens.
    pub(crate) reply_reserve_tokens: u64,
    /// The constant Claude Code subtracts beside the reserve, in tokens.
    pub(crate) constant_tokens: u64,
}

/// The values of Claude Code's two compaction keys for one bound; a key left `None` is not set.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct ClaudeCompactionKeys {
    /// The window key, in tokens.
    pub(crate) window_tokens: Option<u64>,
    /// The percentage key.
    pub(crate) percent: Option<f64>,
}

/// A key's value outside the range Claude Code takes, which it would answer as success and drop.
#[derive(Debug, thiserror::Error)]
#[error("Claude Code's compaction key {key} would be {value}, outside the range it takes")]
pub(crate) struct ClaudeCompactionValueRefused {
    /// The key.
    pub(crate) key: &'static str,
    /// The value it would have been sent.
    pub(crate) value: String,
}

/// Maps `percent`, a bound in percent of the model's window, onto Claude Code's keys over
/// `figures`. A percent outside the session's stops is read at the nearer stop; at the model's own
/// point the keys stay unset unless the model's compaction source is `auto`. Fails, naming the
/// value, where a key would fall outside the range Claude Code takes: a window outside 100,000 to
/// 1,000,000 tokens, or a percentage outside 1 to 100.
#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "token counts stay far below 2^52, which an f64 holds exactly, and a point is never \
              negative"
)]
pub(crate) fn map_claude_compaction_bound(
    percent: f64,
    figures: &ClaudeCompactionFigures,
) -> Result<ClaudeCompactionKeys, ClaudeCompactionValueRefused> {
    let window = figures.window_tokens;
    let buffer = figures
        .reply_reserve_tokens
        .saturating_add(figures.constant_tokens);
    let top_stop = share_percent(figures.own_point_tokens, window);
    let bottom_stop = figures
        .bottom_stop_percent
        .map_or(0.0, |bottom_stop| bottom_stop.min(top_stop));
    let percent = percent.max(bottom_stop).min(top_stop);
    if percent >= top_stop {
        let window_tokens = if figures.is_auto_source {
            Some(checked_window(
                figures.own_point_tokens.saturating_add(buffer),
            )?)
        } else {
            None
        };
        return Ok(ClaudeCompactionKeys {
            window_tokens,
            percent: None,
        });
    }
    let point = (window as f64 * percent / 100.0).round() as u64;
    if point.saturating_add(buffer) >= CLAUDE_SMALLEST_COMPACT_WINDOW_TOKENS {
        return Ok(ClaudeCompactionKeys {
            window_tokens: Some(checked_window(point.saturating_add(buffer))?),
            percent: None,
        });
    }
    // The smallest window Claude Code takes, so the model compacts early whatever its source; on a
    // model whose own window is smaller, Claude Code is taken to cap the key at that window.
    let percent_of = CLAUDE_SMALLEST_COMPACT_WINDOW_TOKENS
        .min(window)
        .saturating_sub(figures.reply_reserve_tokens);
    // Claude Code floors the window less the reserve times the percentage, so the percentage is
    // rounded up at its fourth decimal for that floor to land on the point.
    let percent_key = (point as f64 * 1_000_000.0 / percent_of as f64).ceil() / 10_000.0;
    if !(1.0..=100.0).contains(&percent_key) {
        return Err(ClaudeCompactionValueRefused {
            key: CLAUDE_AUTO_COMPACT_PERCENT_KEY,
            value: percent_key.to_string(),
        });
    }
    Ok(ClaudeCompactionKeys {
        window_tokens: Some(CLAUDE_SMALLEST_COMPACT_WINDOW_TOKENS),
        percent: Some(percent_key),
    })
}

impl ClaudeCompactionKeys {
    /// The keys as a process's environment entries, each set key once; an unset key is left out.
    pub(crate) fn environment(&self) -> Vec<(&'static str, String)> {
        let window = self
            .window_tokens
            .map(|window_tokens| (CLAUDE_AUTO_COMPACT_WINDOW_KEY, window_tokens.to_string()));
        let percent = self
            .percent
            .map(|percent| (CLAUDE_AUTO_COMPACT_PERCENT_KEY, percent.to_string()));
        window.into_iter().chain(percent).collect()
    }
}

/// Maps the setting on the original model window. A later move reuses those figures because
/// a fresh report would already include the previous cap. Fails if the process cannot report
/// or take a compaction point.
pub(crate) async fn apply_claude_compaction_bound(
    figures: &ClaudeHeldFigures,
    process: &ClaudeCompactionProcess<'_>,
    running_model: &str,
    provider_account_id: &ProviderAccountId,
    setting: CompactionSetting,
    previous: ClaudeCompaction,
) -> Result<ClaudeCompaction, Box<dyn Error + Send + Sync>> {
    let model = match previous.figures {
        Some(model) => model,
        None => read_uncapped_figures(figures, process, running_model, provider_account_id).await?,
    };
    let keys = map_claude_compaction_bound(setting.percent(), &model)?;
    if keys != previous.keys {
        let values = keys.environment();
        // The flag patch replaces the document's entire env. An empty value releases a key
        // that the previous point needed and the next one no longer uses.
        let mut pairs: Vec<_> = values
            .iter()
            .map(|(key, value)| (*key, value.as_str()))
            .collect();
        if previous.keys.percent.is_some() && keys.percent.is_none() {
            pairs.push((CLAUDE_AUTO_COMPACT_PERCENT_KEY, ""));
        }
        if previous.keys.window_tokens.is_some() && keys.window_tokens.is_none() {
            pairs.push((CLAUDE_AUTO_COMPACT_WINDOW_KEY, ""));
        }
        send_environment(process, &pairs).await?;
    }
    Ok(ClaudeCompaction {
        setting: Some(setting),
        figures: Some(model),
        keys,
    })
}

async fn read_uncapped_figures(
    figures: &ClaudeHeldFigures,
    process: &ClaudeCompactionProcess<'_>,
    running_model: &str,
    provider_account_id: &ProviderAccountId,
) -> Result<ClaudeCompactionFigures, Box<dyn Error + Send + Sync>> {
    let reserve = figures
        .read_reply_reserve_for(process.legs, running_model, provider_account_id)
        .await?;
    let (reply_reserve_tokens, constant_tokens) = match reserve {
        ClaudeReplyReserve::Read {
            reply_reserve_tokens,
            constant_tokens,
            ..
        } => (reply_reserve_tokens, constant_tokens),
        ClaudeReplyReserve::Unread { reason } => return Err(reason.into()),
    };
    let fresh;
    let usage = if let Some(usage) = process.opening_usage {
        Some(usage)
    } else {
        fresh = request_claude_context_usage(process.channel).await?;
        fresh.as_deref()
    };
    read_claude_compaction_figures(usage, reply_reserve_tokens, constant_tokens)?
        .ok_or_else(|| "Claude Code reported no automatic compaction point.".into())
}

/// Applies a slider change to the running process. Only a successful send changes the setting
/// a fork or restart inherits.
pub(crate) async fn change_claude_compaction_bound(
    figures: &ClaudeHeldFigures,
    live: &LiveClaudeSession,
    setting: Option<CompactionSetting>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let turn = live.compaction_changes.lock().await;
    apply_live_bound(figures, live, setting, turn).await
}

async fn apply_live_bound(
    figures: &ClaudeHeldFigures,
    live: &LiveClaudeSession,
    setting: Option<CompactionSetting>,
    _turn: tokio::sync::MutexGuard<'_, ()>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let (mut current, model) = {
        let settings = lock(&live.settings);
        (settings.compaction, settings.running_model.clone())
    };
    let process = ClaudeCompactionProcess::from(live);
    let mut applied = if let Some(setting) = setting {
        // A slider change can reach the lock before the reroute's background task.
        // Neither may measure a new model through the old model's cap.
        if current.figures.is_none() && current.keys != ClaudeCompactionKeys::default() {
            clear_keys(&process).await?;
            current.keys = ClaudeCompactionKeys::default();
            lock(&live.settings).compaction.keys = current.keys;
        }
        let account = live.admitted_provider_account_id();
        apply_claude_compaction_bound(figures, &process, &model, &account, setting, current).await?
    } else {
        clear_keys(&process).await?;
        ClaudeCompaction::default()
    };
    let mut settings = lock(&live.settings);
    if settings.running_model != model {
        // A reroute arrived during the send. Its task needs the actual keys to clear,
        // while the figures belong to the previous model.
        applied.figures = None;
    }
    settings.compaction = applied;
    Ok(())
}

impl<'live> From<&'live LiveClaudeSession> for ClaudeCompactionProcess<'live> {
    fn from(live: &'live LiveClaudeSession) -> Self {
        Self {
            channel: &*live.channel,
            document_environment: &live.document_environment,
            legs: &live.spawn_bound_legs,
            opening_usage: None,
        }
    }
}

/// A chosen model holds the turn from before the switch. A reroute takes it on its
/// background task, where a slider change may already have applied the new bound.
pub(crate) async fn reapply_claude_compaction_bound(
    figures: &ClaudeHeldFigures,
    live: &LiveClaudeSession,
    turn: tokio::sync::MutexGuard<'_, ()>,
) {
    let current = lock(&live.settings).compaction;
    if current.setting.is_none() || current.figures.is_some() {
        return;
    }
    if let Err(error) = apply_live_bound(figures, live, current.setting, turn).await {
        record_unheard_claude_failure(
            DriverDiagnosticKind::CompactionBoundApplyFailed,
            live.session_id,
            "setting the compaction bound again after a model move",
            &*error,
        );
    }
}

async fn clear_keys(
    process: &ClaudeCompactionProcess<'_>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    send_environment(
        process,
        &[
            (CLAUDE_AUTO_COMPACT_WINDOW_KEY, ""),
            (CLAUDE_AUTO_COMPACT_PERCENT_KEY, ""),
        ],
    )
    .await
}

// Sends the settings document's `env` with the updated keys.
async fn send_environment(
    process: &ClaudeCompactionProcess<'_>,
    pairs: &[(&str, &str)],
) -> Result<(), Box<dyn Error + Send + Sync>> {
    process
        .channel
        .send_control_request(ClaudeControlRequest::ApplyFlagSettings {
            settings: ClaudeFlagSettings {
                env: Some(compose_environment_patch(
                    process.document_environment,
                    pairs,
                )),
                ..ClaudeFlagSettings::default()
            },
        })
        .await?;
    Ok(())
}

// `window_tokens` where Claude Code takes it as the window key, else the refusal naming it.
fn checked_window(window_tokens: u64) -> Result<u64, ClaudeCompactionValueRefused> {
    if (CLAUDE_SMALLEST_COMPACT_WINDOW_TOKENS..=CLAUDE_LARGEST_COMPACT_WINDOW_TOKENS)
        .contains(&window_tokens)
    {
        return Ok(window_tokens);
    }
    Err(ClaudeCompactionValueRefused {
        key: CLAUDE_AUTO_COMPACT_WINDOW_KEY,
        value: window_tokens.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::{ClaudeCompactionFigures, map_claude_compaction_bound};
    use crate::session::reply_reserve::{
        CLAUDE_AUTO_COMPACT_PERCENT_KEY, CLAUDE_AUTO_COMPACT_WINDOW_KEY,
    };

    // A 200,000 window whose own point is 167,000: a reserve of 20,000 and a constant of 13,000,
    // so the window key reaches every point from 67,000 up.
    fn figures(is_auto_source: bool) -> ClaudeCompactionFigures {
        ClaudeCompactionFigures {
            window_tokens: 200_000,
            own_point_tokens: 167_000,
            bottom_stop_percent: None,
            is_auto_source,
            reply_reserve_tokens: 20_000,
            constant_tokens: 13_000,
        }
    }

    // Killed by the percentage key alone, by the reserve left out of the window key, and by a
    // percent past the top stop sent as typed.
    #[rstest]
    #[case::window_key_at_its_lowest_point(
        33.5,
        false,
        &[(CLAUDE_AUTO_COMPACT_WINDOW_KEY, "100000")]
    )]
    #[case::window_key_above(35.0, false, &[(CLAUDE_AUTO_COMPACT_WINDOW_KEY, "103000")])]
    #[case::percent_key_below(
        33.0,
        false,
        &[(CLAUDE_AUTO_COMPACT_WINDOW_KEY, "100000"), (CLAUDE_AUTO_COMPACT_PERCENT_KEY, "82.5")]
    )]
    #[case::own_point_with_a_model_default_source(83.5, false, &[])]
    #[case::past_the_top_stop_read_at_it(
        95.0,
        true,
        &[(CLAUDE_AUTO_COMPACT_WINDOW_KEY, "200000")]
    )]
    fn a_bound_maps_onto_claude_codes_keys(
        #[case] percent: f64,
        #[case] is_auto_source: bool,
        #[case] expected: &[(&str, &str)],
    ) {
        let keys = map_claude_compaction_bound(percent, &figures(is_auto_source))
            .expect("every case maps inside Claude Code's ranges")
            .environment();
        let keys: Vec<(&str, &str)> = keys
            .iter()
            .map(|(key, value)| (*key, value.as_str()))
            .collect();
        assert_eq!(keys, expected);
    }
}
