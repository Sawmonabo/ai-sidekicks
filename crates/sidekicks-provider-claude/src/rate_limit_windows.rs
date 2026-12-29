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
use sidekicks_contracts::provider::driver::usage_limit::{
    ProviderUsageLimitCause, ProviderUsageLimitResetBoundary, ProviderUsageLimitSignal,
};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::port::usage_sink::ProviderQuotaWindow;
use sidekicks_std::mutex_lock::lock;

/// The provider's kind for each weekly model meter.
pub(crate) const WEEKLY_SCOPED: &str = "weekly_scoped";

// This rolling allowance needs the name from the login's latest usage read.
const SCOPED_WINDOW: &str = "seven_day_overage_included";

/// The same meter must keep its identity and display name on both usage reads and turns.
pub(crate) enum ClaudeLimit<'a> {
    /// The account's five-hour window.
    Session,
    /// The weekly window across models.
    Weekly,
    /// A distinct weekly window named by the provider.
    Model(&'a str),
}

impl<'a> ClaudeLimit<'a> {
    fn from_event(name: &str, scoped_model: Option<&'a str>) -> Option<Self> {
        match name {
            "five_hour" => Some(Self::Session),
            "seven_day" => Some(Self::Weekly),
            "seven_day_opus" => Some(Self::Model("Opus")),
            "seven_day_sonnet" => Some(Self::Model("Sonnet")),
            SCOPED_WINDOW => scoped_model.map(Self::Model),
            _ => None,
        }
    }

    fn id(&self) -> String {
        match self {
            Self::Session => "session".to_owned(),
            Self::Weekly => "weekly_all".to_owned(),
            Self::Model(name) => compose_scoped_limit_id(WEEKLY_SCOPED, name),
        }
    }

    /// Read a meter saved by either source of quota figures.
    pub(crate) fn from_id(id: &'a str) -> Option<Self> {
        match id {
            "session" => Some(Self::Session),
            "weekly_all" => Some(Self::Weekly),
            _ => Some(Self::Model(
                id.strip_prefix(WEEKLY_SCOPED)?.strip_prefix(':')?,
            )),
        }
    }

    /// Attach a percentage and optional provider reset to this meter.
    pub(crate) fn window(
        self,
        used_percent: f64,
        resets_at: Option<Timestamp>,
    ) -> ProviderQuotaWindow {
        const WEEK: i64 = 7 * 24 * 60;
        let (minutes, label) = match self {
            Self::Session => (5 * 60, None),
            Self::Weekly => (WEEK, None),
            Self::Model(name) => (WEEK, Some(name.to_owned())),
        };
        ProviderQuotaWindow {
            limit_id: self.id(),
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

// One rolling window from its `utilization` share and its `resetsAt` seconds.
fn read_window(
    name: &str,
    window: &Map<String, Value>,
    scoped_model: Option<&str>,
) -> Option<ProviderQuotaWindow> {
    let limit = ClaudeLimit::from_event(name, scoped_model)?;
    let percent = window.get("utilization")?.as_f64()? * 100.0;
    if !percent.is_finite() || percent < 0.0 {
        return None;
    }
    Some(limit.window(percent, read_reset(window)))
}

fn read_reset(window: &Map<String, Value>) -> Option<Timestamp> {
    Timestamp::from_second(window.get("resetsAt")?.as_i64()?).ok()
}

fn reports_overage(info: &Map<String, Value>) -> bool {
    ["isUsingOverage", "overageInUse"].iter().any(|field| {
        info.get(*field)
            .is_some_and(|value| value.as_bool() != Some(false))
    })
}

/// Warnings and the option to buy extra usage are not evidence that this turn used it.
pub(crate) fn blocks_automatic_recap(members: &Map<String, Value>) -> bool {
    members
        .get("rate_limit_info")
        .and_then(Value::as_object)
        .is_some_and(|info| {
            reports_overage(info)
                || info.get("status").and_then(Value::as_str) == Some("rejected")
                || info.get("rateLimitType").and_then(Value::as_str) == Some("overage")
                || info.get("errorCode").and_then(Value::as_str) == Some("credits_required")
        })
}

/// Evidence from the lead's current request. A warning, a full window or an API
/// retry alone cannot establish that Claude refused the request on this plan.
#[derive(Clone, Debug, Default)]
pub(crate) struct ClaudeRequestAllowance {
    rejected: Option<ProviderUsageLimitSignal>,
    rate_error: Option<bool>,
}

impl ClaudeRequestAllowance {
    /// Replace, including on recovery or an unknown rejection.
    pub(crate) fn observe(
        &mut self,
        members: &Map<String, Value>,
        account: &ProviderAccountId,
        generation: CredentialGeneration,
        scoped_model: Option<&str>,
    ) {
        self.rejected = None;
        let Some(info) = members.get("rate_limit_info").and_then(Value::as_object) else {
            return;
        };
        if info.get("status").and_then(Value::as_str) != Some("rejected")
            || ["errorCode", "limitScope"]
                .iter()
                .any(|field| info.get(*field).is_some_and(|v| !v.is_null()))
            || reports_overage(info)
            || info.get("overageStatus").and_then(Value::as_str) == Some("rejected")
            || matches!(
                info.get("overageDisabledReason").and_then(Value::as_str),
                Some(
                    "out_of_credits"
                        | "seat_tier_zero_credit_limit"
                        | "group_zero_credit_limit"
                        | "member_zero_credit_limit"
                )
            )
        {
            return;
        }
        let Some(name) = info.get("rateLimitType").and_then(Value::as_str) else {
            return;
        };
        let limit = ClaudeLimit::from_event(name, scoped_model);
        // A rejected model window is still a known rolling refusal if its label is missing.
        if limit.is_none() && name != SCOPED_WINDOW {
            return;
        }
        let reset_boundary = read_reset(info)
            .or_else(|| read_reset(info.get("unifiedWindows")?.get(name)?.as_object()?))
            .and_then(WireInstant::from_timestamp)
            .map(|resets_at| ProviderUsageLimitResetBoundary { resets_at });
        self.rejected = Some(ProviderUsageLimitSignal {
            cause: ProviderUsageLimitCause::PlanAllowanceExhausted,
            provider_account_id: account.clone(),
            credential_generation: generation,
            limit_id: limit.and_then(|limit| FreeFormText::new(limit.id()).ok()),
            reset_boundary,
        });
    }

    /// Only a rejected request needs its original login checked at the end of the turn.
    pub(crate) fn rejected_account(&self) -> Option<&ProviderAccountId> {
        self.rejected
            .as_ref()
            .map(|signal| &signal.provider_account_id)
    }

    /// A conflicting error, including overload or billing, takes precedence.
    pub(crate) fn assistant_error(&mut self, error: &str) {
        self.rate_error = Some(error == "rate_limit" && self.rate_error != Some(false));
    }

    /// Corroborate the rolling refusal with the failed request's terminal evidence.
    pub(crate) fn confirmed(
        self,
        frame: &Value,
        five_hour_line: bool,
    ) -> Option<ProviderUsageLimitSignal> {
        let rejected = self.rejected?;
        let meter = rejected
            .limit_id
            .as_ref()
            .and_then(|id| ClaudeLimit::from_id(id.as_str()));
        if frame.get("is_error").and_then(Value::as_bool) != Some(true)
            || self.rate_error == Some(false)
            || (five_hour_line && !matches!(meter, Some(ClaudeLimit::Session)))
        {
            return None;
        }
        match frame.get("api_error_status") {
            None | Some(Value::Null) if five_hour_line || self.rate_error == Some(true) => {
                Some(rejected)
            }
            Some(status) if status.as_u64() == Some(429) => Some(rejected),
            _ => None,
        }
    }
}
