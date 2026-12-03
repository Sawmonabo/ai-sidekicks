//! Claude Code's limits read of one account's home: `get_usage` on a process that keeps nothing,
//! run on a folder the daemon makes for the read over the account's own credential store, with
//! Claude Code's debug log written there. The reply is read in the order Claude Code answers it: a
//! refusal of the request, then whether plan limits apply, then the limits. The windows are the
//! reply's `limits[]` rows classified by their `kind`, never by a label, so an account with no
//! `session` row has no five-hour window; only a reply without rows is read by its flat keys.

use std::io;
use std::path::Path;

use futures::FutureExt;
use futures::future::BoxFuture;
use jiff::Timestamp;
use serde_json::value::RawValue;
use serde_json::{Map, Value};
use sidekicks_contracts::event::usage::compose_scoped_limit_id;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::wire::text::FreeFormText;

use crate::account::read_folder::run_in_read_folder;
use crate::driver::ProviderAccountFolders;
use crate::driver::claude::account::ClaudeAccountLegs;
use crate::driver::claude::rate_limit_windows::{SESSION_WINDOW_MINUTES, WEEKLY_WINDOW_MINUTES};
use crate::driver::claude::session::errors::ClaudeSessionError;
use crate::driver::claude::session::transport::channel::ClaudeProcessChannel;
use crate::driver::claude::session::transport::control::ClaudeControlRequest;
use crate::driver::claude::spawn::environment::{ClaudeAccountFolders, ClaudeProcessHome};
use crate::driver::claude::spawn::launch::control_only::{
    ClaudeShortProcess, compose_claude_control_only_arguments,
};
use crate::driver::contract::account::{
    ObservedAccountIdentity, ProviderAccountFigures, ProviderObservation, ProviderObserveLegs,
};
use crate::driver::contract::error::DriverError;
use crate::port::usage_sink::ProviderQuotaWindow;

/// The data folder's folder of the limits reads' own folders, one per read.
const CLAUDE_LIMITS_READ_FOLDER: [&str; 2] = ["claude", "limits-read"];

/// The debug log's name in a read's folder.
const DEBUG_FILE_NAME: &str = "debug.log";

/// The debug lines that name a refused sign-in on the way to the usage read: Claude Code's
/// bootstrap fetch, then its profile fetch, each followed by the failure's text.
const BOOTSTRAP_FAILURE_LINE: &str = "[Bootstrap] Fetch failed: ";
const PROFILE_FAILURE_LINE: &str = "Failed to fetch oauth profile from OAuth token: ";

impl ProviderObserveLegs for ClaudeAccountLegs {
    fn observe(
        &self,
        provider_account_id: ProviderAccountId,
        folders: ProviderAccountFolders,
    ) -> BoxFuture<'_, Result<ProviderObservation, DriverError>> {
        observe_claude_limits(self, provider_account_id, folders).boxed()
    }

    /// Yes: each read starts a Claude Code process of its own.
    fn reads_one_at_a_time(&self) -> bool {
        true
    }

    /// Yes: a Claude Code turn's events name only the windows its answer's headers carried, so a
    /// turn's end is followed by a whole read.
    fn reads_at_turn_end(&self) -> bool {
        true
    }
}

// Reads `provider_account_id`'s limits through `get_usage`, in a folder of the read's own over
// the account's credential store, and notes the model its weekly window over one model names.
// Fails as the folder cannot be made, the build cannot be resolved, the process cannot start or
// gives no answer, or the debug log cannot be read.
async fn observe_claude_limits(
    legs: &ClaudeAccountLegs,
    provider_account_id: ProviderAccountId,
    folders: ProviderAccountFolders,
) -> Result<ProviderObservation, DriverError> {
    run_in_read_folder(
        &legs.sources.0.data_folder,
        &CLAUDE_LIMITS_READ_FOLDER,
        async |folder| {
            let folders = ClaudeAccountFolders::from(&folders);
            let executable = legs
                .sources
                .resolve_build_on(
                    ClaudeProcessHome::AccountStore {
                        folder,
                        credential_store_folder: &folders.credential_store_folder,
                    },
                    &[],
                )
                .await?;
            let debug_file = folder.join(DEBUG_FILE_NAME);
            let mut arguments = compose_claude_control_only_arguments(None);
            arguments.extend([
                "--debug-file".to_owned(),
                debug_file.to_string_lossy().into_owned(),
            ]);
            let short = ClaudeShortProcess::start(
                &legs.launcher,
                &executable,
                arguments,
                legs.launcher.control_only_folder().await?,
                Some(provider_account_id.clone()),
                None,
                false,
            )
            .await?;
            let answer = read_usage(&short).await;
            // Closed before its log is read, so every line it wrote is on disk.
            short.close().await;
            let reading = read_usage_reply(answer?.as_deref());
            Ok(match reading {
                UsageReading::Limits {
                    windows,
                    plan,
                    scoped_model,
                } => {
                    if let Some(scoped_model) = scoped_model {
                        legs.usage_probe_models
                            .note(provider_account_id.clone(), scoped_model);
                    }
                    if windows.is_empty() {
                        ProviderObservation::Unanswered
                    } else {
                        ProviderObservation::Figures(ProviderAccountFigures {
                            windows,
                            identity: ObservedAccountIdentity {
                                plan: plan.and_then(|plan| FreeFormText::new(plan).ok()),
                                ..ObservedAccountIdentity::default()
                            },
                            refreshed_at: None,
                        })
                    }
                }
                UsageReading::Fieldless => {
                    if is_sign_in_refused_in(&debug_file).await? {
                        ProviderObservation::SignInRefusedBeforeAnswer
                    } else {
                        ProviderObservation::RefusedInBand
                    }
                }
                UsageReading::SignedOut => ProviderObservation::SignInGone,
                UsageReading::Unread => ProviderObservation::Unanswered,
            })
        },
    )
    .await
}

// Initializes `short` and sends `get_usage`, answering its reply; `None` where Claude Code refused
// the request, which a build or context that does not serve it does, or answered with no reply.
async fn read_usage(
    short: &ClaudeShortProcess,
) -> Result<Option<Box<RawValue>>, ClaudeSessionError> {
    short.initialize().await?;
    match short
        .process
        .send_control_request(ClaudeControlRequest::GetUsage {
            skip_behaviors: true,
        })
        .await
    {
        Ok(answer) => Ok(answer.response),
        Err(ClaudeSessionError::ControlRequestRefused { .. }) => Ok(None),
        Err(error) => Err(error),
    }
}

/// What one `get_usage` reply said of the account's limits.
#[derive(Debug, PartialEq)]
enum UsageReading {
    /// The reply carried the account's limits: its windows, its plan as Claude Code names it, and
    /// the model its weekly window over one model is for.
    Limits {
        windows: Vec<ProviderQuotaWindow>,
        plan: Option<String>,
        scoped_model: Option<String>,
    },
    /// Plan limits apply and the reply carried none: the usage endpoint refused the read.
    Fieldless,
    /// Plan limits do not apply and no plan is named: the account's store holds no sign-in.
    SignedOut,
    /// Claude Code refused the request, or the reply is one no rule above reads.
    Unread,
}

// Reads a reply in Claude Code's order: `None` (the request refused) first, then
// `rate_limits_available`, then `rate_limits`. `reply` is untrusted provider output.
fn read_usage_reply(reply: Option<&RawValue>) -> UsageReading {
    let Some(reply) = reply else {
        return UsageReading::Unread;
    };
    let Ok(Value::Object(reply)) = serde_json::from_str::<Value>(reply.get()) else {
        return UsageReading::Unread;
    };
    let plan = reply
        .get("subscription_type")
        .and_then(Value::as_str)
        .map(str::to_owned);
    match reply.get("rate_limits_available").and_then(Value::as_bool) {
        Some(false) if plan.is_none() => UsageReading::SignedOut,
        Some(false) | None => UsageReading::Unread,
        Some(true) => match reply.get("rate_limits").and_then(Value::as_object) {
            None => UsageReading::Fieldless,
            Some(rate_limits) => UsageReading::Limits {
                windows: read_limit_windows(rate_limits),
                plan,
                scoped_model: read_scoped_model(rate_limits),
            },
        },
    }
}

// The windows of `rate_limits`: its `limits[]` rows where it carries them, an empty list meaning
// no meter; else its flat `five_hour` and `seven_day` keys, `null` or absent each no window.
fn read_limit_windows(rate_limits: &Map<String, Value>) -> Vec<ProviderQuotaWindow> {
    match rate_limits.get("limits").and_then(Value::as_array) {
        Some(rows) => rows
            .iter()
            .filter_map(|row| read_limit_row(row.as_object()?))
            .collect(),
        None => [
            ("five_hour", "session", SESSION_WINDOW_MINUTES),
            ("seven_day", "weekly_all", WEEKLY_WINDOW_MINUTES),
        ]
        .into_iter()
        .filter_map(|(key, limit_id, window_mins)| {
            let window = rate_limits.get(key)?.as_object()?;
            Some(ProviderQuotaWindow {
                limit_id: limit_id.to_owned(),
                window_mins: Some(window_mins),
                label: None,
                used_percent: read_percent(window.get("utilization"))?,
                resets_at: read_reset(window),
            })
        })
        .collect(),
    }
}

// One `limits[]` row by its `kind`: `session`, `weekly_all`, or `weekly_scoped` named for its
// model; any other kind, or a scoped row naming no model, is no account limit read here.
fn read_limit_row(row: &Map<String, Value>) -> Option<ProviderQuotaWindow> {
    let (limit_id, window_mins) = match row.get("kind")?.as_str()? {
        "session" => ("session".to_owned(), SESSION_WINDOW_MINUTES),
        "weekly_all" => ("weekly_all".to_owned(), WEEKLY_WINDOW_MINUTES),
        "weekly_scoped" => {
            let model = row
                .get("scope")?
                .get("model")?
                .get("display_name")?
                .as_str()
                .filter(|name| !name.is_empty())?;
            (
                compose_scoped_limit_id("weekly_scoped", model),
                WEEKLY_WINDOW_MINUTES,
            )
        }
        _ => return None,
    };
    Some(ProviderQuotaWindow {
        limit_id,
        window_mins: Some(window_mins),
        label: None,
        used_percent: read_percent(row.get("percent"))?,
        resets_at: read_reset(row),
    })
}

// A share used, already in percent in this reply.
fn read_percent(value: Option<&Value>) -> Option<f64> {
    value
        .and_then(Value::as_f64)
        .filter(|percent| percent.is_finite())
}

// The reset time an ISO 8601 `resets_at` names; `None` where it names none or none that parses.
fn read_reset(window: &Map<String, Value>) -> Option<Timestamp> {
    window
        .get("resets_at")
        .and_then(Value::as_str)
        .and_then(|reset| reset.parse().ok())
}

// The first model `model_scoped` names, which the account's weekly window over one model is for.
fn read_scoped_model(rate_limits: &Map<String, Value>) -> Option<String> {
    rate_limits
        .get("model_scoped")?
        .as_array()?
        .iter()
        .find_map(|row| {
            row.get("display_name")?
                .as_str()
                .filter(|name| !name.is_empty())
        })
        .map(str::to_owned)
}

// Whether the read's debug log names a 401 from the bootstrap or the profile fetch, a sign-in
// refused before the fieldless answer; a log never written names none. Fails as the log cannot be
// read.
async fn is_sign_in_refused_in(debug_file: &Path) -> Result<bool, DriverError> {
    let log = match tokio::fs::read(debug_file).await {
        Ok(log) => log,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(DriverError::Internal(Box::new(error))),
    };
    Ok(String::from_utf8_lossy(&log)
        .lines()
        .any(is_sign_in_refusal_line))
}

// A bootstrap failure whose text is the status 401, or a profile failure whose error names it.
fn is_sign_in_refusal_line(line: &str) -> bool {
    let after = |marker: &str| line.find(marker).map(|at| &line[at + marker.len()..]);
    after(BOOTSTRAP_FAILURE_LINE).is_some_and(|failure| failure.trim() == "401")
        || after(PROFILE_FAILURE_LINE)
            .is_some_and(|failure| failure.trim_end().ends_with("status code 401"))
}
