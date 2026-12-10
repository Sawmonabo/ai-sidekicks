//! The one mapping from a compaction bound, a percent of the session model's window, onto Claude
//! Code's own pair of keys. Claude Code compacts at its window less the reply reserve and a
//! constant, so the window key for a point is the point plus both; it raises a window key below
//! its smallest window to that window, so a lower point is reached only through the percentage
//! key, a percent of that window less the reply reserve, which never raises the point. The pair is
//! set on a process as it starts and again when it moves to another model.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::error::Error;

use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::settings::CompactPercent;
use sidekicks_provider::driver::context_window::share_percent;
use sidekicks_provider::driver::diagnostics::DriverDiagnosticKind;

use crate::session::context_reading::read_claude_compaction_figures;
use crate::session::errors::record_unheard_claude_failure;
use crate::session::establishment::figures::ClaudeHeldFigures;
use crate::session::reply_reserve::{
    CLAUDE_AUTO_COMPACT_PERCENT_KEY, CLAUDE_AUTO_COMPACT_WINDOW_KEY,
    CLAUDE_LARGEST_COMPACT_WINDOW_TOKENS, CLAUDE_SMALLEST_COMPACT_WINDOW_TOKENS,
    ClaudeReplyReserve,
};
use crate::session::state::LiveClaudeSession;
use crate::session::transport::channel::ClaudeProcessChannel;
use crate::session::transport::control::{
    ClaudeContextUsageDetail, ClaudeControlRequest, ClaudeFlagSettings,
};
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
}

/// The figures a bound is mapped on, each read from Claude Code for the session's model.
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

/// Sets the person's compaction `percent` on `process`, running `running_model` on
/// `provider_account_id`'s account, as Claude Code's own keys. They win over any the person's own
/// settings set, since the flag layer outranks those, and are mapped on a context read taken before
/// the app sets either key, with the model's reply reserve. A report with no compaction point
/// leaves the process never compacting, as Claude Code's settings keep it. Fails as the reserve,
/// the read or the send fails, the report names no window, or a key falls outside Claude Code's
/// range.
pub(crate) async fn apply_claude_compaction_bound(
    figures: &ClaudeHeldFigures,
    process: &ClaudeCompactionProcess<'_>,
    running_model: &str,
    provider_account_id: &ProviderAccountId,
    percent: CompactPercent,
) -> Result<(), Box<dyn Error + Send + Sync>> {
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
    let usage = process
        .channel
        .send_control_request(ClaudeControlRequest::GetContextUsage {
            detail: ClaudeContextUsageDetail::Summary,
        })
        .await?;
    let figures = read_claude_compaction_figures(
        usage.response.as_deref(),
        reply_reserve_tokens,
        constant_tokens,
    )?;
    let Some(figures) = figures else {
        return Ok(());
    };
    let keys = map_claude_compaction_bound(f64::from(percent.get()), &figures)?.environment();
    if keys.is_empty() {
        return Ok(());
    }
    let pairs: Vec<(&str, &str)> = keys
        .iter()
        .map(|(key, value)| (*key, value.as_str()))
        .collect();
    send_environment(process, &pairs).await
}

/// Sets the person's compaction `percent` again on `live`'s process once it moved to
/// `running_model`: the pair is taken off, so the context read shows Claude Code's own point for
/// that model, then mapped and sent again. A failure leaves the process at Claude Code's own point
/// and is reported as a diagnostic.
pub(crate) async fn reapply_claude_compaction_bound(
    figures: &ClaudeHeldFigures,
    live: &LiveClaudeSession,
    running_model: &str,
    percent: CompactPercent,
) {
    let process = ClaudeCompactionProcess {
        channel: &*live.channel,
        document_environment: &live.document_environment,
        legs: &live.spawn_bound_legs,
    };
    let account = live.admitted_provider_account_id();
    let reapplied = match send_environment(&process, &[]).await {
        Ok(()) => {
            apply_claude_compaction_bound(figures, &process, running_model, &account, percent).await
        }
        Err(error) => Err(error),
    };
    if let Err(error) = reapplied {
        record_unheard_claude_failure(
            DriverDiagnosticKind::CompactionBoundApplyFailed,
            live.session_id,
            "setting the compaction bound again after a model move",
            &*error,
        );
    }
}

// Sends the settings document's `env` with `pairs` over it; with none, the document's alone, which
// takes the pair off.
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
