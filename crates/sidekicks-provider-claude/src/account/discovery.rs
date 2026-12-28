//! Claude Code reports the same subscription fields for a completed managed login and
//! the terminal's own profile. Only the provider opens its login store.

use std::path::Path;

use serde::Deserialize;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_platforms::{PathRules, Spawner};
use sidekicks_provider::account::command::passive_guest;
use sidekicks_provider::driver::contract::account::ObservedAccountIdentity;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::inbound_json::decode_inbound_json;
use sidekicks_provider::installation::UpdateSource;
use sidekicks_provider::lenient_json::read_lenient;
use sidekicks_provider::spawned_version::ResolvedProviderExecutable;

use super::ClaudeAccountLegs;
use super::credentials::credential_folder;
use crate::DESCRIPTOR;
use crate::lifecycle::internal;
use crate::spawn::environment::{ClaudeProcessHome, claude_profile_places};
use crate::spawn::launch::control_only::CLAUDE_SUBSCRIPTION_SOURCE;
use crate::spawn::one_shot_command::{ClaudeCommandInput, run_claude_one_shot_reply};

const STATUS_OUTPUT_CAP: usize = 64 * 1024;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LoginStatus {
    logged_in: bool,
    auth_method: String,
    #[serde(default, deserialize_with = "read_lenient")]
    email: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    org_id: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    org_name: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    subscription_type: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    login_expires_at: Option<String>,
}

pub(super) struct Subscription {
    pub(super) identity: ObservedAccountIdentity,
    pub(super) expires_at: Option<WireInstant>,
}

/// Ask only the selected terminal installation for status. A sleeping distribution
/// may stay unavailable. No conversation, usage read or interactive login is started.
pub(super) async fn terminal_identity(
    legs: &ClaudeAccountLegs,
) -> Result<Option<ObservedAccountIdentity>, DriverError> {
    let sources = &legs.sources.0;
    let guest = passive_guest(
        &sources.spawner,
        &legs.pool,
        &sources.command_search,
        &DESCRIPTOR,
        None,
        None,
    )
    .await?;
    let executable = legs
        .sources
        .resolve_build_on(guest.as_ref(), ClaudeProcessHome::TerminalStatus)
        .await?;
    let (rules, home) = guest
        .as_ref()
        .map_or((PathRules::NATIVE, &sources.home_folder), |guest| {
            (PathRules::Posix, &guest.user_home)
        });
    let environment = &executable.environment;
    // The provider's folder resolver can fall back to the native home. Never apply
    // that fallback to a guest that lost its login environment.
    if guest.is_some()
        && rules
            .environment_value(environment, rules.home_environment_name())
            .is_none()
    {
        return Ok(None);
    }
    let profile = claude_profile_places(environment, rules, home);
    let Some(store) = credential_folder(environment, rules) else {
        return Ok(None);
    };
    let config = profile.config_folder.as_path();
    let separate = (store != config).then_some(store.as_path());
    for folder in std::iter::once(config).chain(separate) {
        if !folder.to_str().is_some_and(|path| rules.is_absolute(path)) {
            return Ok(None);
        }
        let managed = match &guest {
            Some(guest) => guest.is_managed_profile(&sources.spawner, folder).await,
            None => UpdateSource::is_managed_native_profile(&sources.data_folder, folder).await,
        };
        if managed.map_err(internal)? {
            return Ok(None);
        }
    }
    let working_folder = legs.launcher.control_folder_for(guest.as_deref()).await?;
    let status = read_subscription(
        &sources.spawner,
        &executable,
        None,
        &working_folder,
        ClaudeCommandInput::Closed,
    )
    .await?;
    Ok(status.map(|status| status.identity))
}

/// Only a successful JSON status identifying a subscription can name the account.
/// Never include a command reply or private profile field in a diagnostic.
pub(super) async fn read_subscription(
    spawner: &Spawner,
    executable: &ResolvedProviderExecutable,
    account_home: Option<&Path>,
    working_folder: &Path,
    input: ClaudeCommandInput<'_>,
) -> Result<Option<Subscription>, DriverError> {
    let (ended, reply) = run_claude_one_shot_reply(
        spawner,
        executable,
        &["auth", "status", "--json"],
        account_home,
        working_folder,
        STATUS_OUTPUT_CAP,
        input,
    )
    .await
    .map_err(internal)?;
    let Some(reply) = reply.filter(|_| ended.is_success()) else {
        return Ok(None);
    };
    let decoded = decode_inbound_json(&reply);
    if !decoded.trim_start().starts_with('{') {
        return Ok(None);
    }
    let Ok(status) = serde_json::from_str::<LoginStatus>(&decoded) else {
        return Ok(None);
    };
    if !status.logged_in || status.auth_method != CLAUDE_SUBSCRIPTION_SOURCE {
        return Ok(None);
    }
    Ok(Some(Subscription {
        identity: ObservedAccountIdentity {
            email: status.email.and_then(|text| FreeFormText::new(text).ok()),
            plan: status
                .subscription_type
                .and_then(|text| FreeFormText::new(text).ok()),
            org_id: status.org_id.and_then(|text| FreeFormText::new(text).ok()),
            org_name: status
                .org_name
                .and_then(|text| FreeFormText::new(text).ok()),
        },
        expires_at: status
            .login_expires_at
            .and_then(|text| WireInstant::try_from(text).ok()),
    }))
}
