//! Reads Codex's account rate-limit readings into a usage-limit signal with the reset boundary the
//! provider reported, filed under the account and credential generation of the conversation that
//! met the limit.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use jiff::Timestamp;
use serde_json::{Map, Value};
use sidekicks_contracts::agent::definition::binding::ProviderToken;
use sidekicks_contracts::provider::account::record::{
    CredentialGeneration, PROVIDER_QUOTA_LIMIT_ID_MAX_LEN, ProviderAccountId,
};
use sidekicks_contracts::provider::driver::usage_limit::{
    ProviderUsageLimitCause, ProviderUsageLimitResetBoundary, ProviderUsageLimitSignal,
};
use sidekicks_contracts::run::failure_cause::UsageWorkspaceRole;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::record_readers::read_present_member;

use self::banner::CodexBanner;
use crate::service::command::catalog::CatalogCredential;
pub(crate) mod banner;

/// The allowance or workspace credits the provider reported spent.
#[derive(Clone, Debug)]
pub(crate) enum CodexReportedLimit {
    /// A window that can reset, including the cap set by a workspace.
    Plan {
        /// The bucket carrying the provider's reached mark.
        limit_id: Option<FreeFormText<PROVIDER_QUOTA_LIMIT_ID_MAX_LEN>>,
        /// Who met the cap, absent for an ordinary plan allowance.
        workspace_role: Option<UsageWorkspaceRole>,
        /// The last spent window to lift, where Codex supplied its reset.
        reset_boundary: Option<ProviderUsageLimitResetBoundary>,
    },
    /// A balance that requires a purchase, never a scheduled resume.
    Credits(UsageWorkspaceRole),
}

/// Only possible failure frames need to carry a reached limit through the routing queues.
pub(crate) type CodexFailureLimit = Option<Arc<CodexUsageAtReceipt>>;

/// The payer and limit when a possible failure reached the connection reader.
#[derive(Debug)]
pub(crate) struct CodexUsageAtReceipt {
    /// The service's payer at receipt, even if it has changed before delivery.
    pub(crate) payer: ProviderAccountId,
    /// Withdrawn when the original credential is superseded.
    pub(crate) login: Arc<CatalogCredential>,
    /// Only the decision needed to record the failure, without the account's other readings.
    pub(crate) limit: CodexReportedLimit,
}

/// The limit id Codex itself gives a snapshot that names none.
pub(crate) const CODEX_DEFAULT_LIMIT_ID: &str = "codex";

/// One limit's windows as last read: the read's own, with each later push's present members laid
/// over them.
#[derive(Clone, Debug, Default, PartialEq)]
struct CodexLimitWindows {
    name: Option<ProviderToken>,
    normal_model: Option<ProviderToken>,
    primary: Option<Value>,
    secondary: Option<Value>,
    has_credits: Option<bool>,
    spend_control_reached: Option<bool>,
}

/// The account's one reached mark: the `rateLimitReachedType` last stated, and the limit whose
/// reading stated it.
#[derive(Clone, Debug, PartialEq)]
struct CodexRateLimitReached {
    reached_type: Value,
    limit_id: String,
}

/// What the account's rate-limit readings say so far: each limit's windows, kept per `limitId` and
/// never merged across limits, and the one reached mark. A complete read replaces it whole; a
/// push, which is sparse, is merged member by member into its own limit.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct CodexRateLimitObservation {
    windows_by_limit_id: BTreeMap<String, CodexLimitWindows>,
    reached: Option<CodexRateLimitReached>,
    banner: Option<CodexBanner>,
    // Only an identity-checked full reply can authorize leaving a temporary model.
    ordinary_usage_recovered: bool,
}

impl CodexRateLimitObservation {
    /// Use the fastest cadence required by ordinary usage or a selected model's bucket.
    pub(crate) fn refresh_interval(&self, models: &std::collections::HashSet<&str>) -> Duration {
        let peak = self
            .windows_by_limit_id
            .iter()
            .filter(|(id, windows)| {
                id.as_str() == CODEX_DEFAULT_LIMIT_ID
                    || windows
                        .name
                        .as_ref()
                        .is_some_and(|name| models.contains(name.as_str()))
            })
            .flat_map(|(_, windows)| windows.primary.iter().chain(windows.secondary.iter()))
            .filter_map(|window| window.get("usedPercent")?.as_f64())
            .reduce(f64::max)
            .unwrap_or_default();
        Duration::from_secs(if peak >= 99.0 {
            5
        } else if peak >= 90.0 {
            15
        } else if peak >= 75.0 {
            30
        } else {
            60
        })
    }

    /// Which ordinary model supplies the displayed settings for this active quota alias.
    pub(crate) fn normal_model(&self, alias: &str) -> Option<&str> {
        self.windows_by_limit_id
            .values()
            .find(|bucket| {
                bucket
                    .name
                    .as_ref()
                    .is_some_and(|name| name.as_str() == alias)
            })?
            .normal_model
            .as_ref()
            .map(ProviderToken::as_str)
    }

    /// The provider's applicable remedy, withdrawn on a conflicting update.
    pub(crate) fn notice(&self) -> Option<&Arc<banner::UsageBanner>> {
        match &self.banner {
            Some(CodexBanner::Presented(banner)) => Some(banner),
            Some(CodexBanner::Withdrawn) | None => None,
        }
    }

    /// A complete reply confirmed ordinary usage, with no subsequent stop.
    pub(crate) fn recovered(&self) -> bool {
        self.ordinary_usage_recovered
    }

    /// A live notice takes priority until the session settles this occurrence.
    pub(crate) fn applicable_notice(&self, selected: &str) -> Option<&Arc<banner::UsageBanner>> {
        self.notice().filter(|notice| {
            notice.applies_to(selected) || notice.blocked.as_deref() == Some(selected)
        })
    }

    /// Only Codex's ordinary allowance can warrant checking for a lower-credit model.
    pub(crate) fn approaching_limit(&self) -> bool {
        let Some(windows) = self.windows_by_limit_id.get(CODEX_DEFAULT_LIMIT_ID) else {
            return false;
        };
        let blocked = windows.spend_control_reached == Some(true)
            || self
                .reached
                .as_ref()
                .is_some_and(|mark| mark.reached_type.as_str().is_some_and(is_workspace_stop));
        (blocked || windows.has_credits != Some(true))
            && windows
                .primary
                .iter()
                .chain(&windows.secondary)
                .any(|window| {
                    window
                        .get("usedPercent")
                        .and_then(Value::as_f64)
                        .is_some_and(|used| used >= 90.0)
                })
    }

    /// Each window read, with the limit it belongs to and whether it sits in the limit's secondary
    /// slot: a limit's primary window, then its secondary one, limits in id order.
    pub(crate) fn windows(&self) -> impl Iterator<Item = (&str, bool, &Value)> {
        self.windows_by_limit_id
            .iter()
            .flat_map(|(limit_id, windows)| {
                [
                    (false, windows.primary.as_ref()),
                    (true, windows.secondary.as_ref()),
                ]
                .into_iter()
                .filter_map(move |(is_secondary, window)| {
                    Some((limit_id.as_str(), is_secondary, window?))
                })
            })
    }

    /// Copy only the slots supplied by pending pushes for a sparse filing.
    pub(crate) fn selected_windows(&self, supplied: BTreeSet<(String, bool)>) -> Self {
        let mut selected = Self::default();
        for (id, secondary) in supplied {
            if let Some(source) = self.windows_by_limit_id.get(&id) {
                let target = selected.windows_by_limit_id.entry(id).or_default();
                target.name.clone_from(&source.name);
                if secondary {
                    target.secondary.clone_from(&source.secondary);
                } else {
                    target.primary.clone_from(&source.primary);
                }
            }
        }
        selected
    }

    /// The provider's exact model alias for an additional limit, when supplied.
    pub(crate) fn model_alias(&self, id: &str) -> Option<&str> {
        if id == CODEX_DEFAULT_LIMIT_ID {
            return None;
        }
        self.windows_by_limit_id
            .get(id)?
            .name
            .as_ref()
            .map(ProviderToken::as_str)
    }

    /// Lays `pushed`, the pushes merged since a complete read was sent, over this read: each
    /// window and the reached mark they hold replace the read's, so no push is undone by a read
    /// that left before it.
    pub(crate) fn lay_pushes_over(&mut self, pushed: &Self) {
        for (limit_id, pushed_windows) in &pushed.windows_by_limit_id {
            let windows = self
                .windows_by_limit_id
                .entry(limit_id.clone())
                .or_default();
            if pushed_windows.name.is_some() {
                windows.name.clone_from(&pushed_windows.name);
            }
            if pushed_windows.normal_model.is_some() {
                windows
                    .normal_model
                    .clone_from(&pushed_windows.normal_model);
            }
            if let Some(primary) = &pushed_windows.primary {
                windows.primary = Some(primary.clone());
            }
            if let Some(secondary) = &pushed_windows.secondary {
                windows.secondary = Some(secondary.clone());
            }
            windows.has_credits = pushed_windows.has_credits.or(windows.has_credits);
            if pushed_windows.spend_control_reached == Some(true) {
                self.ordinary_usage_recovered = false;
            }
            windows.spend_control_reached = pushed_windows
                .spend_control_reached
                .or(windows.spend_control_reached);
        }
        if let Some(reached) = &pushed.reached {
            self.record_reached(reached.clone());
        }
        if matches!(pushed.banner, Some(CodexBanner::Withdrawn)) {
            self.banner = Some(CodexBanner::Withdrawn);
        }
    }

    // A different explicit cause makes the old remedy stale. Sparse omissions have no effect.
    fn record_reached(&mut self, reached: CodexRateLimitReached) {
        self.ordinary_usage_recovered = false;
        if self
            .reached
            .as_ref()
            .is_some_and(|previous| previous.reached_type != reached.reached_type)
        {
            self.banner = Some(CodexBanner::Withdrawn);
        }
        self.reached = Some(reached);
    }
}

/// Whether an `account/rateLimits/updated` push is a hard stop, as Codex's own client reads one: a
/// credits-depleted or workspace usage-limit arm, or a spend control reached.
pub(crate) fn is_codex_hard_stop(update: &Value) -> bool {
    let Some(snapshot) = update.get("rateLimits").and_then(Value::as_object) else {
        return false;
    };
    let is_hard_reached = read_present_member(snapshot, "rateLimitReachedType")
        .and_then(Value::as_str)
        .is_some_and(is_workspace_stop);
    is_hard_reached
        || read_present_member(snapshot, "spendControlReached").and_then(Value::as_bool)
            == Some(true)
}

fn is_workspace_stop(reached_type: &str) -> bool {
    workspace_limit(reached_type, None, None).is_some()
}

fn workspace_limit(
    reached_type: &str,
    limit_id: Option<FreeFormText<PROVIDER_QUOTA_LIMIT_ID_MAX_LEN>>,
    reset_boundary: Option<ProviderUsageLimitResetBoundary>,
) -> Option<CodexReportedLimit> {
    use UsageWorkspaceRole::{Member, Owner};
    let role = match reached_type {
        "workspace_owner_credits_depleted" => return Some(CodexReportedLimit::Credits(Owner)),
        "workspace_member_credits_depleted" => return Some(CodexReportedLimit::Credits(Member)),
        "workspace_owner_usage_limit_reached" => Owner,
        "workspace_member_usage_limit_reached" => Member,
        _ => return None,
    };
    Some(CodexReportedLimit::Plan {
        limit_id,
        workspace_role: Some(role),
        reset_boundary,
    })
}

/// `resetsAt` read as seconds since the epoch, as Codex documents it (read as milliseconds, every
/// boundary would land decades early), cut to whole milliseconds. `None` outside the range a
/// timestamp holds.
#[expect(
    clippy::cast_possible_truncation,
    reason = "the milliseconds are whole, and a value past i64 saturates to one jiff refuses"
)]
pub(crate) fn read_codex_epoch_seconds(epoch_seconds: f64) -> Option<Timestamp> {
    Timestamp::from_millisecond((epoch_seconds * 1000.0).trunc() as i64).ok()
}

/// `resetsAt` as [`read_codex_epoch_seconds`] reads it, as a wire instant; `None` outside the
/// range a wire instant holds.
pub(crate) fn codex_epoch_seconds_to_wire_instant(epoch_seconds: f64) -> Option<WireInstant> {
    WireInstant::from_timestamp(read_codex_epoch_seconds(epoch_seconds)?)
}

/// The observation an `account/rateLimits/read` reply gives: the whole set, read from
/// `rateLimitsByLimitId`, else from `rateLimits` under its own limit id. Nothing earlier survives
/// it, a reached mark included.
pub(crate) fn observe_codex_rate_limit_read(reply: &Value) -> CodexRateLimitObservation {
    let mut observation = observe_codex_rate_limit_windows(reply);
    // The complete reply's banner belongs to the whole set of buckets. Subsequent pushes
    // can withdraw it, including those laid back over the reply while the read was out.
    observation.banner = CodexBanner::read(reply);
    // Even an unsupported banner prevents recovery. Only the provider's authenticated
    // full-read result can authorize a return, never a reset time or a derived percentage.
    if let (Some(allowed), Some(snapshot)) = (
        reply.get("ordinaryUsageAllowed").and_then(Value::as_bool),
        reply.get("rateLimits").and_then(Value::as_object),
    ) {
        let credits = snapshot.get("credits").is_some_and(|credits| {
            credits.get("hasCredits") == Some(&Value::Bool(true))
                || credits.get("unlimited") == Some(&Value::Bool(true))
        });
        observation.ordinary_usage_recovered = (allowed || credits)
            && reply
                .get("accountId")
                .and_then(Value::as_str)
                .is_some_and(|id| !id.trim().is_empty())
            && reply.get("rateLimitUpsell").is_none_or(Value::is_null)
            && read_present_member(snapshot, "spendControlReached")
                .is_none_or(|value| value == &Value::Bool(false))
            && read_present_member(snapshot, "rateLimitReachedType").is_none();
    }
    observation
}

/// Extract the windows for a direct account read without parsing a live session's notice.
pub(crate) fn observe_codex_rate_limit_windows(reply: &Value) -> CodexRateLimitObservation {
    let mut observation = CodexRateLimitObservation::default();
    if let Some(snapshots) = reply.get("rateLimitsByLimitId").and_then(Value::as_object) {
        for (limit_id, snapshot) in snapshots {
            if let Some(snapshot) = snapshot.as_object() {
                merge_codex_rate_limit_snapshot(&mut observation, limit_id.clone(), snapshot);
            }
        }
    } else if let Some(snapshot) = reply.get("rateLimits").and_then(Value::as_object) {
        merge_codex_rate_limit_snapshot(&mut observation, read_codex_limit_id(snapshot), snapshot);
    }
    observation
}

/// The observation after one more `account/rateLimits/updated` push: its present members merged
/// into its own limit's windows, and a present `rateLimitReachedType` moving the mark to that
/// limit.
pub(crate) fn observe_codex_rate_limit_update(
    mut observation: CodexRateLimitObservation,
    update: &Value,
) -> CodexRateLimitObservation {
    if let Some(snapshot) = update.get("rateLimits").and_then(Value::as_object) {
        merge_codex_rate_limit_snapshot(&mut observation, read_codex_limit_id(snapshot), snapshot);
    }
    observation
}

/// Only a reported rolling limit can prevent a call pending a known reset.
pub(crate) fn classify_codex_usage_limit_signal(
    observation: &CodexRateLimitObservation,
    provider_account_id: ProviderAccountId,
    credential_generation: CredentialGeneration,
) -> Option<ProviderUsageLimitSignal> {
    let CodexReportedLimit::Plan {
        limit_id,
        reset_boundary,
        ..
    } = observation.reported_limit()?
    else {
        return None;
    };
    Some(ProviderUsageLimitSignal {
        cause: ProviderUsageLimitCause::PlanAllowanceExhausted,
        provider_account_id,
        credential_generation,
        limit_id,
        reset_boundary,
    })
}

impl CodexRateLimitObservation {
    /// Read the provider's explicit reached type. A spent percentage or a spend control
    /// alone never identifies the reason a request failed.
    pub(crate) fn reported_limit(&self) -> Option<CodexReportedLimit> {
        let reached = self.reached.as_ref()?;
        // A sparse spend-control update may leave an older reached marker in the cache.
        let windows = self.windows_by_limit_id.get(&reached.limit_id);
        if reached.reached_type.as_str() == Some("rate_limit_reached")
            && windows.is_some_and(|windows| windows.spend_control_reached == Some(true))
        {
            return None;
        }
        // Only this limit's windows count. The earliest may lift while another still refuses.
        let reset_boundary = windows
            .into_iter()
            .flat_map(|windows| [windows.primary.as_ref(), windows.secondary.as_ref()])
            .filter_map(read_codex_spent_window_reset_epoch_seconds)
            .reduce(f64::max)
            .and_then(codex_epoch_seconds_to_wire_instant)
            .map(|resets_at| ProviderUsageLimitResetBoundary { resets_at });
        let limit_id = FreeFormText::new(reached.limit_id.clone()).ok();
        match reached.reached_type.as_str()? {
            "rate_limit_reached" => Some(CodexReportedLimit::Plan {
                limit_id,
                workspace_role: None,
                reset_boundary,
            }),
            mark => workspace_limit(mark, limit_id, reset_boundary),
        }
    }
}

/// A snapshot's `limitId`, or Codex's own `codex` when it names none.
fn read_codex_limit_id(snapshot: &Map<String, Value>) -> String {
    read_present_member(snapshot, "limitId")
        .and_then(Value::as_str)
        .unwrap_or(CODEX_DEFAULT_LIMIT_ID)
        .to_owned()
}

/// Lays a snapshot over its limit's windows and the mark: a `null` or absent member leaves what
/// was there.
fn merge_codex_rate_limit_snapshot(
    observation: &mut CodexRateLimitObservation,
    mut limit_id: String,
    snapshot: &Map<String, Value>,
) {
    if limit_id.eq_ignore_ascii_case(CODEX_DEFAULT_LIMIT_ID) {
        limit_id.make_ascii_lowercase();
    }
    let windows = observation
        .windows_by_limit_id
        .entry(limit_id.clone())
        .or_default();
    if let Some(name) = read_present_member(snapshot, "limitName").and_then(Value::as_str) {
        windows.name = ProviderToken::new(name.to_owned()).ok();
    }
    if let Some(slug) = read_present_member(snapshot, "normalModelSlug").and_then(Value::as_str) {
        windows.normal_model = ProviderToken::new(slug.to_owned()).ok();
    }
    if let Some(primary) = read_present_member(snapshot, "primary") {
        windows.primary = Some(primary.clone());
    }
    if let Some(secondary) = read_present_member(snapshot, "secondary") {
        windows.secondary = Some(secondary.clone());
    }
    if let Some(credits) = read_present_member(snapshot, "credits") {
        let has_credits = credits.get("hasCredits").and_then(Value::as_bool);
        let unlimited = credits.get("unlimited").and_then(Value::as_bool);
        // A malformed credit report cannot establish that the account is out of credits.
        windows.has_credits = Some((has_credits, unlimited) != (Some(false), Some(false)));
    }
    if let Some(reached) = snapshot.get("spendControlReached").and_then(Value::as_bool) {
        windows.spend_control_reached = Some(reached);
        if reached {
            observation.ordinary_usage_recovered = false;
        }
    }
    if let Some(reached_type) = read_present_member(snapshot, "rateLimitReachedType") {
        observation.record_reached(CodexRateLimitReached {
            reached_type: reached_type.clone(),
            limit_id,
        });
    }
}

/// The window's reset instant in seconds since the epoch, only when the provider marks the window
/// spent (`usedPercent` at least 100). Any number is read, since `usedPercent` is a float in one
/// of Codex's types and an integer in another.
fn read_codex_spent_window_reset_epoch_seconds(window: Option<&Value>) -> Option<f64> {
    let window = window?.as_object()?;
    let used_percent = window.get("usedPercent")?.as_f64()?;
    if used_percent < 100.0 {
        return None;
    }
    window.get("resetsAt")?.as_f64()
}
