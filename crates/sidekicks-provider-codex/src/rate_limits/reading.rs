//! Validate quota replies before replacing a live snapshot or filing the account's set.
//! All supplementary requests share the observer's hold for the same managed login.

use std::sync::OnceLock;

use serde_json::Value;
use sidekicks_contracts::wire::integer::SafeSignedInt;
use sidekicks_provider::account::observer::UsageReadOutcome;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_std::mutex_lock::lock;

use super::{CodexRateLimitFiling, next_quota_order, rate_limit_params, uses_openai_quota};
use crate::account::limits::rolling_period;
use crate::app_server_protocol::ACCOUNT_RATE_LIMITS_READ_METHOD;
use crate::auth_status::CODEX_ACCOUNT_READ_TIMEOUT;
use crate::service::supervisor::CodexService;
use crate::session::errors::CodexError;
use crate::transport::connection::{CodexAppServerConnection, CodexRequests};
use crate::usage_limit_signal::{
    CODEX_DEFAULT_LIMIT_ID, CodexRateLimitObservation, codex_epoch_seconds_to_wire_instant,
    observe_codex_rate_limit_read,
};

/// The usage endpoint asked the client to pause further checks.
pub(crate) const THROTTLED: &str = "429 Too Many Requests";
/// The usage endpoint refused the sign-in used for this check.
pub(crate) const UNAUTHORIZED: &str = "401 Unauthorized";

/// Keep only the status of the usage GET. The backend's error envelope can
/// include the entire request address and response, including personal details.
pub(crate) fn usage_status(message: &str) -> Option<&'static str> {
    let request = message.strip_prefix("failed to fetch codex rate limits: GET ")?;
    let (url, failure) = request.split_once(" failed: ")?;
    if url.contains(char::is_whitespace)
        || !(url.ends_with("/wham/usage") || url.ends_with("/api/codex/usage"))
    {
        return None;
    }
    match failure.split_once("; content-type=")?.0 {
        THROTTLED => Some(THROTTLED),
        UNAUTHORIZED => Some(UNAUTHORIZED),
        _ => None,
    }
}

fn valid_window(window: &Value) -> bool {
    window
        .get("usedPercent")
        .and_then(Value::as_f64)
        .is_some_and(|share| share.is_finite() && share >= 0.0)
        && window.get("windowDurationMins").is_none_or(|duration| {
            duration.is_null()
                || duration
                    .as_i64()
                    .is_some_and(|mins| mins > 0 && SafeSignedInt::new(mins).is_some())
        })
        && window.get("resetsAt").is_none_or(|reset| {
            reset.is_null()
                || reset
                    .as_f64()
                    .and_then(codex_epoch_seconds_to_wire_instant)
                    .is_some()
        })
}

/// A missing or null slot is allowed. A malformed supplied slot cannot clear
/// an older full window. A push may have no slots, for example a credit update.
pub(crate) fn valid_snapshot(snapshot: &Value) -> bool {
    snapshot.is_object()
        && ["limitId", "limitName"].iter().all(|field| {
            snapshot.get(*field).is_none_or(|value| {
                value.is_null() || value.as_str().is_some_and(|name| !name.trim().is_empty())
            })
        })
        && ["primary", "secondary"].iter().all(|slot| {
            snapshot
                .get(*slot)
                .is_none_or(|window| window.is_null() || valid_window(window))
        })
}

/// Match the same source the window reader will consume. Only an absent or
/// null multi-bucket view falls back to the legacy snapshot.
pub(crate) fn valid_reply(reply: &Value) -> bool {
    if reply
        .get("rateLimits")
        .is_some_and(|legacy| !legacy.is_null() && !valid_snapshot(legacy))
    {
        return false;
    }
    match reply.get("rateLimitsByLimitId") {
        Some(Value::Object(buckets)) => buckets.iter().all(|(id, snapshot)| {
            !id.trim().is_empty()
                && valid_snapshot(snapshot)
                && snapshot
                    .get("limitId")
                    .and_then(Value::as_str)
                    .is_none_or(|key| key == id)
        }),
        None | Some(Value::Null) => reply.get("rateLimits").is_some_and(valid_snapshot),
        Some(_) => false,
    }
}

/// A model-specific rolling limit can leave other models eligible only when
/// this read will record the spent meter under its actual model alias.
pub(crate) fn ordinary_snapshot(
    snapshot: &Value,
    key: Option<&str>,
    filing: Option<&CodexRateLimitObservation>,
) -> bool {
    if snapshot
        .get("spendControlReached")
        .is_some_and(|value| !value.is_null() && value.as_bool() != Some(false))
    {
        return false;
    }
    let Some(reached) = snapshot
        .get("rateLimitReachedType")
        .filter(|value| !value.is_null())
    else {
        return true;
    };
    let Some(filing) = filing else {
        return false;
    };
    let id = key
        .or_else(|| snapshot.get("limitId").and_then(Value::as_str))
        .unwrap_or(CODEX_DEFAULT_LIMIT_ID);
    reached.as_str() == Some("rate_limit_reached")
        && filing.model_alias(id).is_some()
        && filing.windows().any(|(meter, _, window)| {
            meter == id
                && window
                    .get("windowDurationMins")
                    .and_then(Value::as_u64)
                    .and_then(rolling_period)
                    .is_some()
                && window
                    .get("usedPercent")
                    .and_then(Value::as_f64)
                    .is_some_and(|used| used >= 100.0)
        })
}

/// Only Codex checks both user and workspace before setting this field. A
/// positive balance or unused window cannot substitute for explicit permission.
pub(crate) fn ordinary_allowed(reply: &Value, filing: Option<&CodexRateLimitObservation>) -> bool {
    reply.get("ordinaryUsageAllowed").and_then(Value::as_bool) == Some(true)
        && reply
            .get("accountId")
            .and_then(Value::as_str)
            .is_some_and(|id| !id.trim().is_empty())
        && reply.get("rateLimits").is_some_and(|snapshot| {
            snapshot.is_object() && ordinary_snapshot(snapshot, None, filing)
        })
        && reply
            .get("rateLimitsByLimitId")
            .and_then(Value::as_object)
            .is_none_or(|buckets| {
                !buckets.is_empty()
                    && buckets
                        .iter()
                        .all(|(id, snapshot)| ordinary_snapshot(snapshot, Some(id), filing))
            })
}

pub(super) fn decode_reply(reply: &str) -> Result<Value, CodexError> {
    serde_json::from_str::<Value>(reply)
        .ok()
        .filter(valid_reply)
        .ok_or_else(|| CodexError::Transport {
            detail: "Codex returned an incomplete usage reading.".to_owned(),
            cause: None,
        })
}

fn unavailable() -> CodexError {
    CodexError::Transport {
        detail: "A Codex usage check is already running or temporarily unavailable.".into(),
        cause: None,
    }
}

impl CodexRateLimitFiling {
    /// A read outside the observer's own home flight. Skip a held meter without
    /// sleeping, and keep the operation bound to the login observed at dispatch.
    pub(super) async fn supplementary<T>(
        &self,
        service: &CodexService,
        read: impl AsyncFnOnce() -> Result<T, CodexError>,
    ) -> Result<T, CodexError> {
        let gate = lock(&self.filed).gate.clone();
        let (Some(gate), Some(account)) = (gate, service.provider_account_id()) else {
            return read().await;
        };
        let credential = service.usage_credential();
        gate.try_read(&account, async |generation| {
            if service.provider_account_id().as_ref() != Some(&account)
                || credential.as_ref().is_some_and(|login| {
                    !login.owns_reading(service, &account) || !login.matches_generation(generation)
                })
            {
                return (Err(unavailable()), UsageReadOutcome::Skipped);
            }
            let result = read().await;
            let outcome = match &result {
                Ok(_) => UsageReadOutcome::Answered,
                Err(CodexError::ProviderRequest { message, .. }) if message == THROTTLED => {
                    UsageReadOutcome::Throttled(None)
                }
                Err(_) => UsageReadOutcome::Unanswered,
            };
            (result, outcome)
        })
        .await
        .map_err(|error| CodexError::Driver(DriverError::Internal(Box::new(error))))?
        .ok_or_else(unavailable)?
    }

    /// The thread may use another provider. Its reading never replaces account windows.
    pub(crate) async fn thread_rate_limits(
        &self,
        service: &CodexService,
        connection: &CodexAppServerConnection,
        thread_id: &str,
    ) -> Option<CodexRateLimitObservation> {
        let account = service.provider_account_id()?;
        self.supplementary(service, async || {
            let verify = || {
                service
                    .serves_account_on(&account, connection)
                    .then_some(())
                    .ok_or_else(unavailable)
            };
            let login = service.usage_credential().filter(|login| {
                uses_openai_quota(service, thread_id) && login.owns_reading(service, &account)
            });
            let sent = OnceLock::new();
            let reply = CodexRequests::checked(connection, &verify)
                .on_queued(&|| {
                    sent.get_or_init(next_quota_order);
                })?
                .request_within(
                    ACCOUNT_RATE_LIMITS_READ_METHOD,
                    &rate_limit_params(Some(thread_id.to_owned())),
                    CODEX_ACCOUNT_READ_TIMEOUT,
                )
                .await?;
            let limits = decode_reply(reply.get())?;
            // This read does not file windows. It may only withdraw an older grant
            // for the original first-party login, never authorize a new one.
            if let (Some(login), Some(order)) = (login, sent.get())
                && !ordinary_allowed(&limits, None)
                && verify().is_ok()
                && uses_openai_quota(service, thread_id)
                && login.owns_reading(service, &account)
            {
                login.stop_ordinary_usage(*order);
            }
            Ok(observe_codex_rate_limit_read(&limits))
        })
        .await
        .ok()
    }
}
