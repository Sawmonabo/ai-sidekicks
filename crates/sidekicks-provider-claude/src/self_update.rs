//! Whether the person keeps Claude Code from updating itself, and which release channel its
//! updates follow, read from their own environment and settings files as Claude Code reads them,
//! never from the daemon's own process environment.

use std::path::{Path, PathBuf};

use futures::future::BoxFuture;
use serde_json::{Map, Value};
use sidekicks_platforms::PathRules;
use sidekicks_provider::driver::install_table::ProviderInstallKind;
use sidekicks_provider::installation::{UpdatePolicy, UpdateSource};
use sidekicks_provider::switch_variable::is_switched_on;

use crate::descriptor::WINGET_PACKAGE;
use crate::mcp::config::{ClaudePersonConfigFiles, check_person_paths};
use crate::session::settings_file::{
    ClaudeSettingsFiles, ClaudeSettingsReadError, find_claude_setting, managed_update_settings,
    read_update_settings,
};

// The settings key holding the variables Claude Code writes into its environment.
const ENV_KEY: &str = "env";
// The settings key naming the release channel.
const AUTO_UPDATES_CHANNEL_KEY: &str = "autoUpdatesChannel";
// The older `.claude.json` key that turns background updates off when `false`.
const AUTO_UPDATES_KEY: &str = "autoUpdates";

/// What the person's own setup says of Claude Code's own updates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ClaudeSelfUpdateReading {
    /// What keeps Claude Code from updating itself, `None` where nothing does.
    pub(crate) kept_from_updating: Option<ClaudeUpdateOptOut>,
    /// The release channel its updates follow.
    pub(crate) channel: ClaudeUpdateChannel,
    /// A person's explicit suppression applies to package manager upgrades too.
    pub(crate) package_automatic: bool,
}

/// What keeps Claude Code from updating itself, named so the section can say where it is set.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ClaudeUpdateOptOut {
    /// A variable set as Claude Code reads it.
    Variable {
        /// The variable.
        variable: ClaudeUpdateOptOutVariable,
        /// Where its deciding value was found.
        source: ClaudeVariableSource,
    },
    /// `autoUpdates: false` in the person's `.claude.json`.
    AutoUpdatesOff {
        /// The person's config file.
        person_config: PathBuf,
    },
}

/// A variable that keeps Claude Code from updating itself, named for what it turns off, in the
/// order the read checks them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClaudeUpdateOptOutVariable {
    /// `DISABLE_UPDATES`, set when it reads as on: blocks every update, `claude update` included.
    AllUpdates,
    /// `DISABLE_AUTOUPDATER`, set when it reads as on: blocks background updates.
    BackgroundUpdates,
    /// `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC`, set when it holds anything, `0` included.
    NonessentialTraffic,
}

/// Where a variable's deciding value was found: a managed settings file's `env` outranks the
/// person's `settings.json`, whose `env` outranks the login shell, as Claude Code applies them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ClaudeVariableSource {
    /// The `env` block of the administrator's managed settings file.
    ManagedSettings {
        /// The managed file.
        file: PathBuf,
    },
    /// The `env` block of the person's own `settings.json`.
    UserSettings {
        /// The settings file.
        file: PathBuf,
    },
    /// The person's login shell environment.
    LoginShell,
}

/// The release channel Claude Code's updates and its latest-version marker follow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClaudeUpdateChannel {
    /// The most recent release, followed when the channel is unset or names no known channel.
    Latest,
    /// A release about a week old that skips major regressions.
    Stable,
}

/// Reads whether the person keeps Claude Code from updating itself, from `environment` (their
/// login shell's, as the daemon captured it), their `config_files` and the managed settings in
/// `managed_settings_folder`, each file read once, and the channel its updates follow. A file that
/// is absent sets nothing. An unreadable or invalid policy cannot authorize an update.
pub(crate) async fn read_claude_self_update(
    environment: &[(String, String)],
    config_files: &ClaudePersonConfigFiles,
    managed_settings_folder: Option<&Path>,
) -> Result<ClaudeSelfUpdateReading, ClaudeSettingsReadError> {
    let mut managed = match managed_settings_folder {
        Some(folder) => managed_update_settings(folder).await,
        None => ClaudeSettingsFiles::default(),
    };
    if !managed.failures.is_empty() {
        return Err(managed.failures.swap_remove(0));
    }
    let user_settings = read_settings(&config_files.user_settings).await?;
    let package_automatic = find_deciding_variable(
        "CLAUDE_CODE_PACKAGE_MANAGER_AUTO_UPDATE",
        environment,
        &config_files.user_settings,
        user_settings.as_ref(),
        &managed,
    )
    .is_none_or(|(value, _)| is_switched_on(&value));
    let mut kept_from_updating = None;
    for variable in ClaudeUpdateOptOutVariable::ALL {
        let deciding = find_deciding_variable(
            variable.name(),
            environment,
            &config_files.user_settings,
            user_settings.as_ref(),
            &managed,
        );
        if let Some((value, source)) = deciding
            && variable.is_set_by(&value)
        {
            kept_from_updating = Some(ClaudeUpdateOptOut::Variable { variable, source });
            break;
        }
    }
    if kept_from_updating.is_none() {
        // Read only when no variable decides, since the file can be large.
        let person_config = read_settings(&config_files.person_config).await?;
        let is_auto_updates_off = person_config
            .as_ref()
            .and_then(|config| find_claude_setting(config, &[AUTO_UPDATES_KEY]))
            == Some(&Value::Bool(false));
        if is_auto_updates_off {
            kept_from_updating = Some(ClaudeUpdateOptOut::AutoUpdatesOff {
                person_config: config_files.person_config.clone(),
            });
        }
    }
    let channel_word = managed
        .find(&[AUTO_UPDATES_CHANNEL_KEY], |value| {
            value.as_str().map(str::to_owned)
        })
        .map(|setting| setting.value)
        .or_else(|| {
            user_settings
                .as_ref()
                .and_then(|settings| find_claude_setting(settings, &[AUTO_UPDATES_CHANNEL_KEY]))
                .and_then(Value::as_str)
                .map(str::to_owned)
        });
    let channel = match channel_word.as_deref() {
        Some("stable") => ClaudeUpdateChannel::Stable,
        Some(_) | None => ClaudeUpdateChannel::Latest,
    };
    Ok(ClaudeSelfUpdateReading {
        package_automatic,
        kept_from_updating,
        channel,
    })
}

impl ClaudeUpdateOptOutVariable {
    // Every variable, in the order the read checks them.
    const ALL: [Self; 3] = [
        Self::AllUpdates,
        Self::BackgroundUpdates,
        Self::NonessentialTraffic,
    ];

    /// The variable's name, as Claude Code reads it.
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::AllUpdates => "DISABLE_UPDATES",
            Self::BackgroundUpdates => "DISABLE_AUTOUPDATER",
            Self::NonessentialTraffic => "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC",
        }
    }

    // Whether `value` turns the variable on, as Claude Code reads it.
    fn is_set_by(self, value: &str) -> bool {
        match self {
            Self::AllUpdates | Self::BackgroundUpdates => is_switched_on(value),
            Self::NonessentialTraffic => !value.is_empty(),
        }
    }
}

// The value of `variable` Claude Code runs with and where it was found: the managed `env`, else
// the person's `settings.json` `env`, else the login shell's; `None` where none sets it.
fn find_deciding_variable(
    variable: &str,
    environment: &[(String, String)],
    user_settings_file: &Path,
    user_settings: Option<&Map<String, Value>>,
    managed: &ClaudeSettingsFiles,
) -> Option<(String, ClaudeVariableSource)> {
    let key_path = [ENV_KEY, variable];
    if let Some(setting) = managed.find(&key_path, env_value_text) {
        return Some((
            setting.value,
            ClaudeVariableSource::ManagedSettings { file: setting.file },
        ));
    }
    let from_user_settings = user_settings
        .and_then(|settings| find_claude_setting(settings, &key_path))
        .and_then(env_value_text);
    if let Some(value) = from_user_settings {
        let source = ClaudeVariableSource::UserSettings {
            file: user_settings_file.to_path_buf(),
        };
        return Some((value, source));
    }
    PathRules::NATIVE
        .environment_value(environment, variable)
        .map(|value| (value.to_owned(), ClaudeVariableSource::LoginShell))
}

// A settings `env` value as the text Claude Code puts in its environment: a string as written, and
// a number or a boolean as JavaScript writes it into one, a whole number without a fraction; any
// other value sets nothing.
fn env_value_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(
            number
                .as_f64()
                .filter(|whole| whole.fract() == 0.0 && whole.abs() < 1e15)
                .map_or_else(|| number.to_string(), |whole| format!("{whole:.0}")),
        ),
        Value::Bool(is_on) => Some(is_on.to_string()),
        Value::Null | Value::Array(_) | Value::Object(_) => None,
    }
}

// One of the person's settings files, `None` where it sets nothing.
async fn read_settings(file: &Path) -> Result<Option<Map<String, Value>>, ClaudeSettingsReadError> {
    read_update_settings(file)
        .await
        .map_err(|failure| ClaudeSettingsReadError {
            path: file.to_path_buf(),
            failure,
        })
}

// User and machine installs have different roots above WinGet's packages folder.
fn is_winget_install(path: &Path) -> bool {
    path.ancestors().any(|folder| {
        folder
            .parent()
            .is_some_and(|root| root.ends_with("WinGet/Packages"))
            && folder
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| name.split_once('_'))
                .is_some_and(|(id, _)| id.eq_ignore_ascii_case(WINGET_PACKAGE))
    })
}

/// Identifies the command's installer and reads the person's own update choices.
pub(crate) fn read_update(
    source: UpdateSource<'_>,
) -> BoxFuture<'_, std::io::Result<UpdatePolicy>> {
    Box::pin(async move {
        let files = check_person_paths(source.data, source.login, source.home).await?;
        let config = files
            .user_settings
            .parent()
            .ok_or(std::io::ErrorKind::InvalidInput)?;
        let profile = source
            .personal_profile(config, &[&files.user_settings, &files.person_config])
            .await?;
        let folder = crate::descriptor::DESCRIPTOR.managed_settings_folder();
        let policy = read_claude_self_update(source.login, &files, folder.as_deref())
            .await
            .map_err(std::io::Error::other)?;
        let kind = if source
            .path
            .starts_with(source.home.join(".local/share/claude/versions"))
            || PathRules::NATIVE == PathRules::Windows
                && source.path == source.home.join(".local/bin/claude.exe")
        {
            ProviderInstallKind::Native
        } else if source
            .path
            .ancestors()
            .any(|dir| dir.ends_with("node_modules/@anthropic-ai/claude-code"))
        {
            ProviderInstallKind::GlobalPackage
        } else if is_winget_install(source.path) {
            ProviderInstallKind::WinGet
        } else {
            ProviderInstallKind::Unknown
        };
        let channel = match policy.channel {
            ClaudeUpdateChannel::Latest => "latest",
            ClaudeUpdateChannel::Stable => "stable",
        };
        Ok(UpdatePolicy {
            profile,
            kind,
            channel,
            automatic_environment: policy.kept_from_updating.is_none().then(Vec::new),
            package_automatic: policy.package_automatic,
            manual: !matches!(
                policy.kept_from_updating,
                Some(ClaudeUpdateOptOut::Variable {
                    variable: ClaudeUpdateOptOutVariable::AllUpdates,
                    ..
                })
            ),
        })
    })
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::is_winget_install;

    #[test]
    fn winget_updates_only_its_own_package_in_either_install_scope() {
        for root in ["AppData/Local/Microsoft", "Program Files"] {
            let packages = Path::new(root).join("WinGet/Packages");
            assert!(is_winget_install(
                &packages.join("Anthropic.ClaudeCode_source/claude.exe")
            ));
            assert!(!is_winget_install(
                &packages.join("Anthropic.ClaudeCodeOther_source/claude.exe")
            ));
        }
    }
}
