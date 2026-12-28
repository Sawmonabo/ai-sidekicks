//! Claude Code's limits read of one account's home: `get_usage` on a process that keeps nothing,
//! run on a folder the daemon makes for the read over the account's own credential store, with
//! Claude Code's debug log written there. The reply is read in the order Claude Code answers it: a
//! refusal of the request, then whether plan limits apply, then the limits. The windows are the
//! reply's `limits[]` rows classified by their `kind`, never by a label, so an account with no
//! `session` row has no five-hour window; only a reply without rows is read by its flat keys.

use std::collections::HashSet;
use std::io::{self, Read as _};
use std::path::Path;
use std::sync::Arc;

use futures::FutureExt;
use futures::future::BoxFuture;
use serde_json::value::RawValue;
use serde_json::{Map, Value};
use sidekicks_contracts::provider::account::record::{
    CredentialGeneration, ProviderAccountId, ProviderAccountUsageWindow,
};
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_platforms::wsl::guest_folders;
use sidekicks_platforms::{Spawner, check_mount_path, entry_identity, file_facts_of, real_path};
use sidekicks_provider::account::read_folder::{ReadFolderSelection, compose_reads_folder};
use sidekicks_provider::driver::ProviderAccountFolders;
use sidekicks_provider::driver::contract::account::{
    ObservedAccountIdentity, ProviderAccountFigures, ProviderObservation, ProviderObserveLegs,
    QuotaPeriod,
};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::rules::RuleFileRequest;
use sidekicks_provider::port::usage_sink::{ProviderQuotaWindow, QuotaCoverage};
use sidekicks_provider::wsl::{GuestHome, GuestTarget, RegisteredFolder};
use sidekicks_std::file::bounded_read::read_within_ceiling;
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::DESCRIPTOR;
use crate::account::ClaudeAccountLegs;
use crate::capabilities::without_larger_window_mark;
use crate::lifecycle::internal;
use crate::rate_limit_windows::{ClaudeLimit, WEEKLY_SCOPED};
use crate::session::errors::ClaudeSessionError;
use crate::session::process::{CLAUDE_OUTPUT_LINE_MAX_BYTES, ClaudeLaunchToken};
use crate::session::rules::FileRequest;
use crate::session::transport::channel::ClaudeProcessChannel;
use crate::session::transport::control::ClaudeControlRequest;
use crate::spawn::launch::control_only::{ClaudeShortProcess, isolated_read_arguments};

/// The data folder's folder of the limits reads' own folders, one per read.
const CLAUDE_LIMITS_READ_FOLDER: [&str; 2] = ["claude", "limits-read"];

/// The debug log's name in a read's folder.
const DEBUG_FILE_NAME: &str = "debug.log";

/// The debug lines that name a refused sign-in on the way to the usage read: Claude Code's
/// bootstrap fetch, then its profile fetch, each followed by the failure's text.
const BOOTSTRAP_FAILURE_LINE: &str = "[Bootstrap] Fetch failed: ";
const PROFILE_FAILURE_LINE: &str = "Failed to fetch oauth profile from OAuth token: ";

/// What one `get_usage` reply said of the account's limits.
#[derive(Debug, PartialEq)]
enum UsageReading {
    /// The reply carried the account's limits: its windows, its plan as Claude Code names it, and
    /// the model its weekly window over one model is for.
    Limits {
        windows: Vec<ProviderQuotaWindow>,
        plan: Option<String>,
        scoped_model: ScopedModel,
        coverage: QuotaCoverage,
    },
    /// Plan limits apply and the reply carried none: the usage endpoint refused the read.
    Fieldless,
    /// Plan limits do not apply and no plan is named: the account's store holds no sign-in.
    SignedOut,
    /// Claude Code refused the request, or the reply is one no rule above reads.
    Unread,
}

// A cached flat reading can omit any knowledge of the account's model meters.
#[derive(Debug, PartialEq)]
enum ScopedModel {
    Unknown,
    Reported(Option<String>),
}

impl ClaudeAccountLegs {
    /// Missing generation evidence disables the optional model hint, never the provider read.
    pub(super) async fn quota_generation(
        &self,
        id: &ProviderAccountId,
    ) -> Option<CredentialGeneration> {
        let accounts = self.ports.provider_accounts.port()?;
        match accounts.read_credential_generation(id.clone()).await {
            Ok(generation) => Some(generation),
            Err(error) => {
                tracing::warn!(
                    error = &*error as &(dyn std::error::Error + 'static),
                    "Claude quota model could not be bound to a sign-in"
                );
                None
            }
        }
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
    let generation = legs.quota_generation(&provider_account_id).await;
    let mut weekly_model = ScopedModel::Unknown;
    let observation = legs
        .read_on_account_store(
            &folders,
            &CLAUDE_LIMITS_READ_FOLDER,
            async |executable, selection| {
                let temporary = selection
                    .temporary
                    .clone()
                    .ok_or_else(|| internal(io::Error::from(io::ErrorKind::InvalidInput)))?;
                let debug_file = temporary.path().join(DEBUG_FILE_NAME);
                let debug_argument = match &executable.guest {
                    Some(_) => sidekicks_platforms::PathRules::NATIVE.posix_form(&debug_file),
                    None => debug_file.to_string_lossy().into_owned(),
                };
                let (working_folder, managed) =
                    legs.launcher.prepare_control_read(executable).await?;
                let mut arguments = isolated_read_arguments(managed, None);
                arguments.extend(["--debug-file".to_owned(), debug_argument]);
                let short = ClaudeShortProcess::start(
                    &legs.launcher,
                    executable,
                    arguments,
                    working_folder,
                    Some(provider_account_id.clone()),
                    Some(ClaudeLaunchToken::for_probe(selection, None)),
                    None,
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
                        coverage,
                    } => {
                        weekly_model = scoped_model;
                        ProviderObservation::Figures(ProviderAccountFigures {
                            windows,
                            coverage,
                            identity: ObservedAccountIdentity {
                                plan: plan.and_then(|plan| FreeFormText::new(plan).ok()),
                                ..ObservedAccountIdentity::default()
                            },
                            refreshed_at: None,
                        })
                    }
                    UsageReading::Fieldless => {
                        if is_sign_in_refused_in(
                            &legs.sources.0.spawner,
                            executable.guest.as_deref(),
                            temporary,
                        )
                        .await?
                        {
                            ProviderObservation::SignInRefusedBeforeAnswer
                        } else {
                            ProviderObservation::Unanswered
                        }
                    }
                    UsageReading::SignedOut => ProviderObservation::SignInGone { reason: None },
                    UsageReading::Unread => ProviderObservation::Unanswered,
                })
            },
        )
        .await?;
    if matches!(observation, ProviderObservation::SignInGone { .. }) {
        weekly_model = ScopedModel::Reported(None);
    }
    if let (Some(generation), ScopedModel::Reported(model)) = (generation, weekly_model) {
        legs.usage_probe_models
            .note(provider_account_id, generation, model);
    }
    Ok(observation)
}

impl ProviderObserveLegs for ClaudeAccountLegs {
    fn terminal_identity(
        &self,
    ) -> BoxFuture<'_, Result<Option<ObservedAccountIdentity>, DriverError>> {
        Box::pin(super::discovery::terminal_identity(self))
    }

    fn quota_applies(&self, limit_id: &str, _label: Option<&str>, model: &str) -> bool {
        let Some(ClaudeLimit::Model(name)) = ClaudeLimit::from_id(limit_id) else {
            return true;
        };
        let model = without_larger_window_mark(model);
        let family = model
            .strip_prefix("claude-")
            .and_then(|id| id.split('-').next());
        !name.is_empty()
            && (model.eq_ignore_ascii_case(name)
                || family.is_some_and(|family| family.eq_ignore_ascii_case(name)))
    }

    fn quota_period(
        &self,
        window: &ProviderAccountUsageWindow,
        model: &str,
    ) -> Option<QuotaPeriod> {
        let id = window.limit_id.as_str();
        match ClaudeLimit::from_id(id)? {
            ClaudeLimit::Session => Some(QuotaPeriod::Short),
            ClaudeLimit::Weekly => Some(QuotaPeriod::Weekly),
            ClaudeLimit::Model(_) => self
                .quota_applies(id, None, model)
                .then_some(QuotaPeriod::Weekly),
        }
    }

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
            Some(rate_limits) => read_limit_windows(rate_limits, plan),
        },
    }
}

// A missing list can carry a cached flat reading. A declared list, including an
// explicit empty one, can retire omitted meters only when every row is understood.
fn read_limit_windows(rate_limits: &Map<String, Value>, plan: Option<String>) -> UsageReading {
    let Some((windows, coverage, scoped_model)) = read_meters(rate_limits) else {
        return UsageReading::Unread;
    };
    let mut named = HashSet::new();
    if !windows
        .iter()
        .all(|window| named.insert(window.limit_id.as_str()))
    {
        return UsageReading::Unread;
    }
    UsageReading::Limits {
        windows,
        plan,
        coverage,
        scoped_model,
    }
}

fn read_meters(
    rate_limits: &Map<String, Value>,
) -> Option<(Vec<ProviderQuotaWindow>, QuotaCoverage, ScopedModel)> {
    if let Some(list) = rate_limits.get("limits").filter(|list| !list.is_null()) {
        let windows = list
            .as_array()?
            .iter()
            .map(|row| read_limit_row(row.as_object()?))
            .collect::<Option<Vec<_>>>()?;
        // A turn's scoped header has no name. Never guess among several meters.
        let mut models = windows.iter().filter_map(|window| window.label.clone());
        let model = models.next().filter(|_| models.next().is_none());
        return Some((windows, QuotaCoverage::Whole, ScopedModel::Reported(model)));
    }
    let mut windows = Vec::new();
    for (key, limit) in [
        ("five_hour", ClaudeLimit::Session),
        ("seven_day", ClaudeLimit::Weekly),
    ] {
        if let Some(row) = rate_limits.get(key).filter(|row| !row.is_null()) {
            windows.push(flat_window(limit, row)?);
        }
    }
    let Some(models) = rate_limits
        .get("model_scoped")
        .filter(|rows| !rows.is_null())
    else {
        return (!windows.is_empty()).then_some((
            windows,
            QuotaCoverage::PartialProbe,
            ScopedModel::Unknown,
        ));
    };
    let rows = models.as_array()?;
    for row in rows {
        windows.push(flat_window(ClaudeLimit::Model(model_name(row)?), row)?);
    }
    let model = match rows.as_slice() {
        [row] => Some(model_name(row)?.to_owned()),
        _ => None,
    };
    Some((
        windows,
        QuotaCoverage::Scoped(WEEKLY_SCOPED),
        ScopedModel::Reported(model),
    ))
}

fn model_name(row: &Value) -> Option<&str> {
    row.get("display_name")?
        .as_str()
        .filter(|name| !name.trim().is_empty())
}

fn flat_window(limit: ClaudeLimit<'_>, row: &Value) -> Option<ProviderQuotaWindow> {
    let window = row.as_object()?;
    let percent = read_percent(window.get("utilization"))
        .or_else(|| read_percent(window.get("utilization_precise")))?;
    usage_window(limit, percent, window)
}

// Classify by kind alone. Scoped rows need their provider-reported display name.
fn read_limit_row(row: &Map<String, Value>) -> Option<ProviderQuotaWindow> {
    let limit = match row.get("kind")?.as_str()? {
        "session" => ClaudeLimit::Session,
        "weekly_all" => ClaudeLimit::Weekly,
        WEEKLY_SCOPED => ClaudeLimit::Model(model_name(row.get("scope")?.get("model")?)?),
        _ => return None,
    };
    usage_window(limit, read_percent(row.get("percent"))?, row)
}

// A share used, already in percent in this reply.
fn read_percent(value: Option<&Value>) -> Option<f64> {
    value
        .and_then(Value::as_f64)
        .filter(|percent| percent.is_finite() && *percent >= 0.0)
}

// An inactive window can have no reset. Reject a malformed reset without exposing its contents.
fn usage_window(
    limit: ClaudeLimit<'_>,
    percent: f64,
    window: &Map<String, Value>,
) -> Option<ProviderQuotaWindow> {
    let resets_at = match window.get("resets_at") {
        None | Some(Value::Null) => None,
        Some(value) => Some(value.as_str()?.parse().ok()?),
    };
    Some(limit.window(percent, resets_at))
}

// Whether the read's debug log names a 401 from the bootstrap or the profile fetch, a sign-in
// refused before the fieldless answer; a log never written names none. Fails as the log cannot be
// read.
async fn is_sign_in_refused_in(
    spawner: &Spawner,
    guest: Option<&GuestHome>,
    folder: ReadFolderSelection,
) -> Result<bool, DriverError> {
    if let Some(guest) = guest {
        folder.verify().await.map_err(internal)?;
        let id = folder
            .path()
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| Uuid::try_parse(name).ok())
            .ok_or_else(|| internal(io::Error::from(io::ErrorKind::InvalidData)))?;
        let refused = RuleFileRequest::send_if_running(
            spawner,
            GuestTarget::Selected(guest),
            DESCRIPTOR.provider_id(),
            &FileRequest::LimitsSignInRefusal(id),
        )
        .await?
        .ok_or_else(|| internal(io::Error::from(io::ErrorKind::NotConnected)))?;
        folder.verify().await.map_err(internal)?;
        return Ok(refused);
    }
    read_within_ceiling(&folder.path().join(DEBUG_FILE_NAME), move |_| {
        read_sign_in_refusal(&folder)
    })
    .await
    .map_err(internal)
}

/// Only a live Claude limits read can answer. The log stays in its distribution.
/// Fail if the original registration or its directory changes during the read.
pub(crate) async fn guest_sign_in_refusal(spawner: &Spawner, id: Uuid) -> io::Result<bool> {
    let reads = compose_reads_folder(&guest_folders(spawner)?.data, &CLAUDE_LIMITS_READ_FOLDER);
    let path = reads.join(id.to_string());
    read_within_ceiling(&path.join(DEBUG_FILE_NAME), move |_| {
        let run = RegisteredFolder::verify(&path)?;
        let refused = read_sign_in_refusal(run.selection())?;
        if !Arc::ptr_eq(&run, &RegisteredFolder::verify(&path)?) {
            return Err(io::ErrorKind::NotConnected.into());
        }
        Ok(refused)
    })
    .await
}

// The same bounded worker opens the fixed child relative to the verified folder on either disk.
fn read_sign_in_refusal(folder: &ReadFolderSelection) -> io::Result<bool> {
    folder.verify_entry()?;
    let path = folder.path();
    let root = real_path(path)?;
    check_mount_path(&root, &root)?;
    let Some((file, facts)) = folder
        .held()?
        .open_isolated_file(path, Path::new(DEBUG_FILE_NAME))?
    else {
        folder.verify_entry()?;
        return Ok(false);
    };
    if facts.size > CLAUDE_OUTPUT_LINE_MAX_BYTES as u64 {
        return Err(io::ErrorKind::FileTooLarge.into());
    }
    folder.verify_entry()?;
    let mut bytes = Zeroizing::new(Vec::new());
    (&file).take(facts.size + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 != facts.size
        || file_facts_of(&file)? != facts
        || entry_identity(&path.join(DEBUG_FILE_NAME))?.identity != facts.identity
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    folder.verify_entry()?;
    Ok(String::from_utf8_lossy(&bytes)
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
