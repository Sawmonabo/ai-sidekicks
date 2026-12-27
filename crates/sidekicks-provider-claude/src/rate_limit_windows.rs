//! Reads Claude Code's `rate_limit_event` into the account's quota windows, named as the account's
//! limits are: `session` for the five-hour window, `weekly_all` for the weekly one, and
//! `weekly_scoped` with its model for the weekly window over one model. Each event's
//! `rate_limit_info` names its windows in `unifiedWindows`, each a utilization share and a reset
//! time in seconds; a build without that member names one window by `rateLimitType`.

use std::collections::HashMap;
use std::sync::Mutex;

use jiff::Timestamp;
use serde_json::{Map, Value};
use sidekicks_contracts::event::usage::compose_scoped_limit_id;
use sidekicks_contracts::provider::account::record::{CredentialGeneration, ProviderAccountId};
use sidekicks_provider::port::usage_sink::ProviderQuotaWindow;
use sidekicks_std::mutex_lock::lock;

/// The provider's kind for each weekly model meter.
pub(crate) const WEEKLY_SCOPED: &str = "weekly_scoped";

/// The same meter must keep its identity and display name on both usage reads and turns.
pub(crate) enum ClaudeLimit<'a> {
    /// The account's five-hour window.
    Session,
    /// The weekly window across models.
    Weekly,
    /// A distinct weekly window named by the provider.
    Model(&'a str),
}

impl ClaudeLimit<'_> {
    /// Attach a percentage and optional provider reset to this meter.
    pub(crate) fn window(
        self,
        used_percent: f64,
        resets_at: Option<Timestamp>,
    ) -> ProviderQuotaWindow {
        const WEEK: i64 = 7 * 24 * 60;
        let (limit_id, minutes, label) = match self {
            Self::Session => ("session".to_owned(), 5 * 60, None),
            Self::Weekly => ("weekly_all".to_owned(), WEEK, None),
            Self::Model(name) => (
                compose_scoped_limit_id(WEEKLY_SCOPED, name),
                WEEK,
                Some(name.to_owned()),
            ),
        };
        ProviderQuotaWindow {
            limit_id,
            window_mins: Some(minutes),
            label,
            used_percent,
            resets_at,
        }
    }
}

/// The model display name each account's latest limits read named for its weekly window over one
/// model, which every process on the account reads its events' windows by.
#[derive(Default)]
pub(crate) struct ClaudeUsageProbeModels(
    Mutex<HashMap<ProviderAccountId, (CredentialGeneration, Option<String>)>>,
);

impl ClaudeUsageProbeModels {
    /// A clear or ambiguous list invalidates the name for this login. An older
    /// reading must never replace the new login's answer.
    pub(crate) fn note(
        &self,
        account: ProviderAccountId,
        generation: CredentialGeneration,
        display_name: Option<String>,
    ) {
        let mut records = lock(&self.0);
        if records
            .get(&account)
            .is_none_or(|(stored, _)| *stored <= generation)
        {
            records.insert(account, (generation, display_name));
        }
    }

    /// Drops the model `account`'s limits reads named, once the account is removed.
    pub(crate) fn forget(&self, account: &ProviderAccountId) {
        lock(&self.0).remove(account);
    }

    /// The display name for a turn that reports the scoped meter without its model name.
    pub(crate) fn model_of(
        &self,
        account: &ProviderAccountId,
        generation: CredentialGeneration,
    ) -> Option<String> {
        lock(&self.0)
            .get(account)
            .filter(|(stored, _)| *stored == generation)
            .and_then(|(_, name)| name.clone())
    }
}

/// Read one turn's sparse quota updates. Omit a model meter unless its display name is known.
pub(crate) fn read_claude_quota_windows(
    members: &Map<String, Value>,
    scoped_model: Option<&str>,
) -> Vec<ProviderQuotaWindow> {
    let Some(info) = members.get("rate_limit_info").and_then(Value::as_object) else {
        return Vec::new();
    };
    match info.get("unifiedWindows").and_then(Value::as_object) {
        Some(windows) => windows
            .iter()
            .filter_map(|(name, window)| read_window(name, window.as_object()?, scoped_model))
            .collect(),
        None => info
            .get("rateLimitType")
            .and_then(Value::as_str)
            .and_then(|name| read_window(name, info, scoped_model))
            .into_iter()
            .collect(),
    }
}

// One window from its `utilization` share and its `resetsAt` seconds. The per-model weekly keys
// and `overage` are no account limit: the limits read carries those.
fn read_window(
    name: &str,
    window: &Map<String, Value>,
    scoped_model: Option<&str>,
) -> Option<ProviderQuotaWindow> {
    let limit = match name {
        "five_hour" => ClaudeLimit::Session,
        "seven_day" => ClaudeLimit::Weekly,
        "seven_day_overage_included" => ClaudeLimit::Model(scoped_model?),
        _ => return None,
    };
    let percent = window.get("utilization")?.as_f64()? * 100.0;
    if !percent.is_finite() || percent < 0.0 {
        return None;
    }
    Some(
        limit.window(
            percent,
            window
                .get("resetsAt")
                .and_then(Value::as_i64)
                .and_then(|seconds| Timestamp::from_second(seconds).ok()),
        ),
    )
}
