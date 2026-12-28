//! Personal input for a managed Codex launch. A positive setting in the user's layer
//! never authorizes a positive command-line override of a restriction on the target.

use std::collections::BTreeMap;
use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sidekicks_platforms::DirectoryIdentity;
use sidekicks_provider::installation::UpdateSource;
use sidekicks_std::file::bounded_read::read_within_ceiling;

use crate::config_read::{
    CODEX_CONFIG_FILE_NAME, CodexConfigFileError, read_codex_config, read_config_on_worker,
    read_feature_switches,
};
use crate::plugins::accounts::files::HOOKS_FILE;
use crate::plugins::accounts::{self, Preferences};
use crate::session::errors::CodexError;
use crate::transport::connection::CodexRequests;

/// The negative switches fixed for a process's lifetime, including through a rejoin.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct LaunchRestrictions {
    no_analytics: bool,
    no_feedback: bool,
    /// Keep the plugin installer and background plugin refreshes off for this process.
    pub(crate) no_plugins: bool,
}

/// Only explicit file-hook choices from the personal user layer. The provider
/// checks its own opaque declaration hash on the destination.
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct HookChoice {
    /// Carry a personal opt-out without ever reviving a disabled target.
    pub(crate) enabled: Option<bool>,
    /// The person's last approval, even when the declaration has since changed.
    pub(crate) trusted_hash: Option<String>,
}

impl HookChoice {
    /// The path may itself contain colons. Keep the suffix exactly as issued by
    /// Codex, including event and both array positions. Never shift a skipped row.
    pub(crate) fn position<'a>(key: &'a str, path: &str) -> Option<&'a str> {
        let suffix = key.strip_prefix(path)?.strip_prefix(':')?;
        let mut parts = suffix.split(':');
        let event = parts.next()?;
        if event.is_empty() || !event.bytes().all(|b| b.is_ascii_lowercase() || b == b'_') {
            return None;
        }
        for _ in 0..2 {
            let index = parts.next()?;
            if index.is_empty() || !index.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
        }
        parts.next().is_none().then_some(suffix)
    }
}

fn personal_hooks(
    config: &toml::Table,
    home: &Path,
    is_default: bool,
) -> BTreeMap<String, HookChoice> {
    let Some(state) = config
        .get("hooks")
        .and_then(|hooks| hooks.get("state"))
        .and_then(toml::Value::as_table)
    else {
        return BTreeMap::new();
    };
    let Ok(root) = UpdateSource::profile_location(home) else {
        return BTreeMap::new();
    };
    // The native default keeps its logical path. An explicit CODEX_HOME is
    // canonicalized, even if it names the very same directory.
    let origin = if is_default { home } else { &root };
    let files = [CODEX_CONFIG_FILE_NAME, HOOKS_FILE].map(|name| (name, origin.join(name)));
    let mut choices = BTreeMap::<String, HookChoice>::new();
    for (key, value) in state {
        let Some((file, position)) = files.iter().find_map(|(name, path)| {
            Some((*name, HookChoice::position(key.trim(), path.to_str()?)?))
        }) else {
            continue;
        };
        // Codex ignores a malformed row and merges trimmed keys field by field.
        if value
            .get("trusted_content_hash")
            .is_some_and(|field| field.as_str().is_none())
        {
            continue;
        }
        let Ok(choice): Result<HookChoice, _> = value.clone().try_into() else {
            continue;
        };
        // After eligibility, bind the approval to the selected root. A link
        // change must not move authority to the next publication.
        let key = format!("{}:{position}", root.join(file).display());
        let current = choices.entry(key).or_default();
        if choice.enabled.is_some() {
            current.enabled = choice.enabled;
        }
        if choice.trusted_hash.is_some() {
            current.trusted_hash = choice.trusted_hash;
        }
    }
    choices
}

/// The only personal data that crosses the guest boundary for launch preparation.
/// Omitted plugin input must not replace any stored choice or authorize old approvals.
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct LaunchSettings {
    /// Restrictions to install before initialize and confirm before admission.
    pub(crate) restrictions: LaunchRestrictions,
    /// Only the person's transferable choices, interpreted on the selected disk.
    pub(crate) preferences: Preferences,
    // Codex uses different user keys for its implicit and explicit homes.
    default_home: bool,
    /// Only the shared plugin, marketplace and hook approval entries, if available.
    pub(crate) plugins: Option<Value>,
    /// Exact user-file keys only, separate from plugin and managed policy.
    pub(crate) hook_choices: BTreeMap<String, HookChoice>,
    /// A guest writes only on the directory it identified before the first read.
    pub(crate) destination: Option<DirectoryIdentity>,
}

impl LaunchSettings {
    /// Read on the selected disk once. A file that cannot establish consent disables
    /// reporting, but does not turn a configuration error into a permission refusal.
    pub(crate) async fn on_disk(
        data: &Path,
        personal: &Path,
        managed: bool,
        default_home: bool,
        user_home: Option<&Path>,
    ) -> io::Result<Self> {
        let path = personal.join(CODEX_CONFIG_FILE_NAME);
        let reading = match UpdateSource::is_managed_native_profile(data, &path).await {
            Ok(true) => return Err(io::ErrorKind::PermissionDenied.into()),
            Ok(false) => {
                let user_home = user_home.map(Path::to_owned);
                read_within_ceiling(personal, move |home| {
                    Ok(Self::read_on_worker(
                        home,
                        managed,
                        default_home,
                        user_home.as_deref(),
                    ))
                })
                .await
            }
            Err(failure) => Err(failure),
        };
        Ok(reading
            .unwrap_or_else(|failure| Err(CodexConfigFileError::Read { path, failure }))
            .unwrap_or_else(|error| unreadable_settings(&error, managed, default_home)))
    }

    /// Reuse the same interpretation after staging the atomic file. Recheck
    /// permission for the resolved source before allowing the worker to read it.
    pub(crate) async fn publication_check(
        &self,
        data: &Path,
        personal: &Path,
        user_home: Option<&Path>,
    ) -> io::Result<impl FnOnce() -> bool + Send + 'static + use<>> {
        let path = personal.join(CODEX_CONFIG_FILE_NAME);
        let selected = read_within_ceiling(&path, UpdateSource::profile_location).await?;
        if UpdateSource::is_managed_native_profile(data, &selected).await? {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let user_home = user_home.map(Path::to_owned);
        let expected = self.clone();
        let personal = personal.to_owned();
        Ok(move || {
            UpdateSource::profile_location(&path).is_ok_and(|actual| actual == selected)
                && Self::read_on_worker(
                    &personal,
                    true,
                    expected.default_home,
                    user_home.as_deref(),
                )
                .is_ok_and(|current| {
                    current.restrictions == expected.restrictions
                        && current.preferences == expected.preferences
                        && current.plugins == expected.plugins
                        && current.hook_choices == expected.hook_choices
                })
        })
    }

    fn read_on_worker(
        personal: &Path,
        managed: bool,
        default_home: bool,
        user_home: Option<&Path>,
    ) -> Result<Self, CodexConfigFileError> {
        let path = personal.join(CODEX_CONFIG_FILE_NAME);
        let config = read_config_on_worker(&path)?.map_or_default(|file| file.table);
        let mut restrictions = LaunchRestrictions {
            no_analytics: disabled(&config, &path, "analytics"),
            no_feedback: disabled(&config, &path, "feedback"),
            no_plugins: managed
                && config.get("features").is_some_and(|features| {
                    features.as_table().is_none_or(|table| {
                        table
                            .get("plugins")
                            .is_some_and(|flag| flag.as_bool() != Some(true))
                    })
                }),
        };
        let preferences = if managed {
            Preferences::read(&config, personal, user_home)
        } else {
            Preferences::default()
        };
        let hook_choices = if managed {
            personal_hooks(&config, personal, default_home)
        } else {
            BTreeMap::new()
        };
        let plugins = if managed {
            selected_plugins(personal, config, &mut restrictions)
        } else {
            None
        };
        Ok(Self {
            restrictions,
            preferences,
            hook_choices,
            default_home,
            plugins,
            destination: None,
        })
    }
}

// Unreadable settings cannot grant reporting consent or enable managed plugins.
fn unreadable_settings(
    error: &CodexConfigFileError,
    managed: bool,
    default_home: bool,
) -> LaunchSettings {
    tracing::warn!(
        error = error as &dyn std::error::Error,
        "the personal Codex settings could not be read, disabling reporting"
    );
    LaunchSettings {
        restrictions: LaunchRestrictions {
            no_analytics: true,
            no_feedback: true,
            no_plugins: managed,
        },
        default_home,
        ..LaunchSettings::default()
    }
}

fn selected_plugins(
    personal: &Path,
    config: toml::Table,
    restrictions: &mut LaunchRestrictions,
) -> Option<Value> {
    match accounts::shared_settings(personal, config) {
        Ok(settings) => Some(settings),
        Err(error) => {
            tracing::warn!(
                error = &error as &dyn std::error::Error,
                "the personal Codex plugins could not be selected"
            );
            restrictions.no_plugins = true;
            None
        }
    }
}

fn disabled(config: &toml::Table, path: &Path, name: &str) -> bool {
    let Some(section) = config.get(name) else {
        return false;
    };
    let key = if let Some(table) = section.as_table() {
        let Some(value) = table.get("enabled") else {
            return false;
        };
        if let Some(enabled) = value.as_bool() {
            return !enabled;
        }
        format!("{name}.enabled")
    } else {
        name.to_owned()
    };
    let error = CodexConfigFileError::Mistyped {
        path: path.to_path_buf(),
        key,
    };
    tracing::warn!(
        error = &error as &dyn std::error::Error,
        "disabling a mistyped Codex privacy setting"
    );
    true
}

#[derive(Deserialize)]
struct EffectivePrivacy {
    analytics: Option<Switch>,
    feedback: Option<Switch>,
}

#[derive(Deserialize)]
struct Switch {
    enabled: Option<bool>,
}

impl LaunchRestrictions {
    /// A login may add restrictions, but cannot relax the process's original denials.
    pub(crate) fn including(self, other: Self) -> Self {
        Self {
            no_analytics: self.no_analytics || other.no_analytics,
            no_feedback: self.no_feedback || other.no_feedback,
            no_plugins: self.no_plugins || other.no_plugins,
        }
    }

    /// Apply last, before the server can report its initialization.
    pub(crate) fn config_overrides(self) -> impl Iterator<Item = String> {
        [
            (self.no_analytics, "analytics.enabled=false"),
            (self.no_feedback, "feedback.enabled=false"),
            (self.no_plugins, "features.plugins=false"),
        ]
        .into_iter()
        .filter(|(disabled, _)| *disabled)
        .map(|(_, setting)| setting.to_owned())
    }

    /// Query only the authorized target. Its effective config includes exact
    /// requirements and exposes feedback alongside analytics as a flattened key.
    pub(crate) async fn confirm<'a>(
        self,
        connection: impl Into<CodexRequests<'a>>,
    ) -> Result<(), CodexError> {
        let connection = connection.into();
        if self.no_analytics || self.no_feedback {
            let config = read_codex_config::<EffectivePrivacy>(connection, None, false)
                .await?
                .config;
            if (self.no_analytics && config.analytics.and_then(|a| a.enabled) != Some(false))
                || (self.no_feedback && config.feedback.and_then(|f| f.enabled) != Some(false))
            {
                return Err(CodexError::Transport {
                    detail: "Codex could not confirm the requested privacy settings.".to_owned(),
                    cause: None,
                });
            }
        }
        if self.no_plugins
            && read_feature_switches(connection, None, ["plugins"]).await? != [Some(false)]
        {
            return Err(CodexError::Transport {
                detail: "Codex could not confirm that plugins are off.".to_owned(),
                cause: None,
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
