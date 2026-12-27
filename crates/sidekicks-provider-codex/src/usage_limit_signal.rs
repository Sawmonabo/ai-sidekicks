//! Reads Codex's account rate-limit readings into a usage-limit signal with the reset boundary the
//! provider reported, filed under the account and credential generation of the conversation that
//! met the limit.

use std::collections::BTreeMap;

use jiff::Timestamp;
use serde_json::{Map, Value};
use sidekicks_contracts::agent::definition::binding::ProviderToken;
use sidekicks_contracts::provider::account::record::{CredentialGeneration, ProviderAccountId};
use sidekicks_contracts::provider::driver::methods::PROVIDER_WIRE_TOKEN_MAX_LEN;
use sidekicks_contracts::provider::driver::usage_limit::{
    ProviderUsageLimitCause, ProviderUsageLimitResetBoundary, ProviderUsageLimitSignal,
};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_provider::record_readers::read_present_member;

/// The `rateLimitReachedType` arms meaning a rolling allowance is spent, which clears when its
/// window turns over. The credits-depleted arms give no signal on purpose: a purchase restores
/// credits, not a window turning over, so there is no reset instant to park a run against.
const CODEX_PLAN_ALLOWANCE_REACHED_TYPES: [&str; 3] = [
    "rate_limit_reached",
    "workspace_owner_usage_limit_reached",
    "workspace_member_usage_limit_reached",
];

/// The `rateLimitReachedType` arms Codex's own client takes as a hard stop, which no complete read
/// sent before it may undo.
const CODEX_HARD_STOP_REACHED_TYPES: [&str; 4] = [
    "workspace_owner_credits_depleted",
    "workspace_member_credits_depleted",
    "workspace_owner_usage_limit_reached",
    "workspace_member_usage_limit_reached",
];

/// The limit id Codex itself gives a snapshot that names none.
pub(crate) const CODEX_DEFAULT_LIMIT_ID: &str = "codex";

/// One limit's windows as last read: the read's own, with each later push's present members laid
/// over them.
#[derive(Clone, Debug, Default, PartialEq)]
struct CodexLimitWindows {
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

// Only keep the models a presentable account banner covers. Copy, actions and destinations
// are untrusted and need not survive the read to decide the lower-credit suggestion.
#[derive(Clone, Debug, PartialEq, Eq)]
enum CodexBanner {
    // Keep a withdrawal in the overlay even if later pushes return to the original mark.
    Withdrawn,
    Account,
    Model(ProviderToken),
    Fallback {
        blocked: String,
        replacements: Vec<String>,
    },
}

impl CodexBanner {
    fn read(raw: &Value) -> Option<Self> {
        let banner = raw.as_object()?;
        let kind = banner.get("banner_type")?.as_str()?;
        let title = banner.get("title")?.as_str()?;
        let description = banner.get("description")?.as_str()?;
        let actions = banner.get("ctas")?.as_array()?;
        let replacements = match banner.get("fallback_model_slugs") {
            Some(slugs) => slugs.as_array()?.as_slice(),
            None => &[],
        };
        if title.len() > 1024
            || title.trim().is_empty()
            || title.lines().count() > 3
            || description.len() > 4096
            || description.lines().count() > 12
            || actions.len() > 8
            || actions.iter().any(|cta| {
                cta.get("action").and_then(Value::as_str).is_none()
                    || cta.get("label").and_then(Value::as_str).is_none()
            })
            || read_present_member(banner, "reset_at").is_some_and(|at| !at.is_i64())
            || read_present_member(banner, "request_url").is_some_and(|url| !url.is_string())
            || banner
                .get("presentation")
                .is_some_and(|mode| !matches!(mode.as_str(), Some("inline" | "dismissible")))
            || replacements.len() > 16
        {
            return None;
        }
        let valid_slug = |value: &Value| {
            value.as_str().is_some_and(|slug| {
                slug.len() <= 256 && !slug.trim().is_empty() && !slug.chars().any(char::is_control)
            })
        };
        let blocked = read_present_member(banner, "blocked_model_slug");
        let model = read_present_member(banner, "model_slug");
        if blocked.is_some_and(|slug| !valid_slug(slug))
            || !replacements.iter().all(valid_slug)
            || model.is_some_and(|slug| !slug.is_string())
        {
            return None;
        }
        if kind == "luna_reserve" {
            return Some(Self::Account);
        }
        if let Some(blocked) = blocked
            && !replacements.is_empty()
        {
            return Some(Self::Fallback {
                blocked: blocked.as_str()?.to_owned(),
                replacements: replacements
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect(),
            });
        }
        let Some(model) = model else {
            return Some(Self::Account);
        };
        // The native model_slug is unbounded. A longer ID cannot match any selected model.
        let model = model.as_str()?;
        if model.chars().nth(PROVIDER_WIRE_TOKEN_MAX_LEN).is_some() {
            return None;
        }
        ProviderToken::new(model.to_owned()).ok().map(Self::Model)
    }

    fn applies_to(&self, selected: &str) -> bool {
        match self {
            Self::Withdrawn => false,
            Self::Account => true,
            Self::Model(model) => model.as_str() == selected,
            // A fallback notice describes the accepted replacement, never the pending move.
            Self::Fallback {
                blocked,
                replacements,
            } => blocked != selected && replacements.iter().any(|name| name == selected),
        }
    }
}

/// What the account's rate-limit readings say so far: each limit's windows, kept per `limitId` and
/// never merged across limits, and the one reached mark. A complete read replaces it whole; a
/// push, which is sparse, is merged member by member into its own limit.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct CodexRateLimitObservation {
    windows_by_limit_id: BTreeMap<String, CodexLimitWindows>,
    reached: Option<CodexRateLimitReached>,
    banner: Option<CodexBanner>,
}

impl CodexRateLimitObservation {
    /// Whether the ordinary allowance warrants checking for a lower-credit model. Only Codex's
    /// own bucket can trigger the suggestion. A backend notice takes precedence.
    pub(crate) fn approaching_limit(&self, selected_model: &str) -> bool {
        let Some(windows) = self.windows_by_limit_id.get(CODEX_DEFAULT_LIMIT_ID) else {
            return false;
        };
        let blocked = windows.spend_control_reached == Some(true)
            || self
                .reached
                .as_ref()
                .is_some_and(|mark| mark.reached_type.as_str().is_some_and(is_workspace_stop));
        !self
            .banner
            .as_ref()
            .is_some_and(|banner| banner.applies_to(selected_model))
            && (blocked || windows.has_credits != Some(true))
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

    /// Lays `pushed`, the pushes merged since a complete read was sent, over this read: each
    /// window and the reached mark they hold replace the read's, so no push is undone by a read
    /// that left before it.
    pub(crate) fn lay_pushes_over(&mut self, pushed: &Self) {
        for (limit_id, pushed_windows) in &pushed.windows_by_limit_id {
            let windows = self
                .windows_by_limit_id
                .entry(limit_id.clone())
                .or_default();
            if let Some(primary) = &pushed_windows.primary {
                windows.primary = Some(primary.clone());
            }
            if let Some(secondary) = &pushed_windows.secondary {
                windows.secondary = Some(secondary.clone());
            }
            windows.has_credits = pushed_windows.has_credits.or(windows.has_credits);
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
    CODEX_HARD_STOP_REACHED_TYPES.contains(&reached_type)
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
    // The complete reply's banner belongs to the whole set of buckets. Subsequent pushes
    // can withdraw it, including those laid back over the reply while the read was out.
    observation.banner = reply.get("rateLimitUpsell").and_then(CodexBanner::read);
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

/// Classifies the account's rate-limit readings as a spent usage allowance, or `None`, which means
/// "not known to be limited". Only the `rateLimitReachedType` arm recognizes one, never prose,
/// `usedPercent` alone, or a turn error's own info, which carries no reset boundary; the boundary
/// is read from the limit the mark names alone. The signal is filed under `provider_account_id`
/// at `credential_generation`, the conversation's, never the account the service carries now: a
/// push from one account's last turn can be read after the service moved to another.
pub(crate) fn classify_codex_usage_limit_signal(
    observation: &CodexRateLimitObservation,
    provider_account_id: ProviderAccountId,
    credential_generation: CredentialGeneration,
) -> Option<ProviderUsageLimitSignal> {
    let reached = observation.reached.as_ref()?;
    // An arm the person can remedy, an unrecognized arm and an absent one all give nothing rather
    // than a default signal; `spendControlReached`, an administrative budget state, is not read.
    let reached_type = reached.reached_type.as_str()?;
    if !CODEX_PLAN_ALLOWANCE_REACHED_TYPES.contains(&reached_type) {
        return None;
    }
    let windows = observation.windows_by_limit_id.get(&reached.limit_id);
    // The latest spent window: the earliest would schedule a resume the other window refuses.
    let latest_spent_reset = windows
        .into_iter()
        .flat_map(|windows| [windows.primary.as_ref(), windows.secondary.as_ref()])
        .filter_map(read_codex_spent_window_reset_epoch_seconds)
        .reduce(f64::max);
    Some(ProviderUsageLimitSignal {
        cause: ProviderUsageLimitCause::PlanAllowanceExhausted,
        provider_account_id,
        credential_generation,
        reset_boundary: latest_spent_reset
            .and_then(codex_epoch_seconds_to_wire_instant)
            .map(|resets_at| ProviderUsageLimitResetBoundary { resets_at }),
    })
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
