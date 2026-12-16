//! Where Claude Code reads the user's and account's own configuration.

use sidekicks_platforms::PathRules;
use std::path::{Path, PathBuf};

use crate::account::credentials::CUSTOM_SIGN_IN_HOST_VARIABLE;
use crate::session::rules::CLAUDE_USER_SETTINGS_FILE;
use crate::spawn::environment::{ClaudeConfigPlaces, claude_configured_places};

// The stem of the person's own config file, `.claude<suffix>.json`, which holds the `user` and
// per-project servers.
const PERSON_CONFIG_FILE_STEM: &str = ".claude";
// The suffix the config file takes where Claude Code's sign-in moves to a custom host.
const CUSTOM_SIGN_IN_CONFIG_SUFFIX: &str = "-custom-oauth";
// The legacy config file in the config folder, read in place of `.claude.json` where it holds
// anything.
const LEGACY_PERSON_CONFIG_FILE: &str = ".config.json";

/// Where the person's own Claude Code config sits: `.claude.json` and `settings.json` in the
/// folder `CLAUDE_CONFIG_DIR` names where the person's environment sets it, as Claude Code reads
/// them, else `.claude.json` in the home folder and `settings.json` in its `.claude` folder; the
/// config file is `.claude-custom-oauth.json` where the environment sets
/// `CLAUDE_CODE_CUSTOM_OAUTH_URL`, and a non-empty legacy `.config.json` in that config folder is
/// read in place of either.
#[derive(Clone, Debug)]
pub(crate) struct ClaudePersonConfigFiles {
    /// The file of the `user` and per-project servers.
    pub(crate) person_config: PathBuf,
    /// The user settings file.
    pub(crate) user_settings: PathBuf,
}

impl ClaudePersonConfigFiles {
    /// The config seen by the person's process where the session works.
    pub(crate) async fn for_process(
        sources: &crate::session::establishment::spawn_sources::ClaudeSpawnSources,
        guest: Option<&sidekicks_provider::wsl::GuestHome>,
    ) -> Self {
        match guest {
            Some(guest) => Self::in_distribution(guest, &guest.environment).await,
            None => Self::resolve(&sources.base_environment.snapshot(), &sources.home_folder).await,
        }
    }

    /// The person's files as a Claude Code process started in `environment` on `home` reads them,
    /// in the folder `CLAUDE_CONFIG_DIR` names, else in `home`: the config file as Claude Code
    /// picks it, a non-empty `.config.json` in the config folder over the `.claude.json` beside
    /// it, which takes the custom sign-in suffix where `CLAUDE_CODE_CUSTOM_OAUTH_URL` holds
    /// anything.
    pub(crate) async fn resolve(environment: &[(String, String)], home: &Path) -> Self {
        let places = claude_configured_places(environment, PathRules::NATIVE)
            .unwrap_or_else(|| ClaudeConfigPlaces::in_home(home.to_path_buf()));
        Self::resolve_in(environment, places).await
    }

    /// Reads Linux settings through the distribution's share without interpreting Linux paths
    /// as relative to the Windows daemon.
    pub(crate) async fn in_distribution(
        guest: &sidekicks_provider::wsl::GuestHome,
        environment: &[(String, String)],
    ) -> Self {
        let places = claude_configured_places(environment, PathRules::Posix).map_or_else(
            || ClaudeConfigPlaces::in_home(guest.host_path(&guest.user_home)),
            |places| ClaudeConfigPlaces {
                config_folder: guest.host_path(&places.config_folder),
                config_file_folder: guest.host_path(&places.config_file_folder),
            },
        );
        Self::resolve_in(environment, places).await
    }

    /// Applies Claude's config file selection inside the two resolved folders.
    pub(super) async fn resolve_in(
        environment: &[(String, String)],
        places: ClaudeConfigPlaces,
    ) -> Self {
        let rules = if sidekicks_platforms::distribution_of(&places.config_folder).is_some() {
            PathRules::Posix
        } else {
            PathRules::NATIVE
        };
        let suffix = rules
            .environment_value(environment, CUSTOM_SIGN_IN_HOST_VARIABLE)
            .filter(|host| !host.is_empty())
            .map_or("", |_host| CUSTOM_SIGN_IN_CONFIG_SUFFIX);
        let person_config_file = format!("{PERSON_CONFIG_FILE_STEM}{suffix}.json");
        let ClaudeConfigPlaces {
            config_folder,
            config_file_folder,
        } = places;
        let person_config = config_file_folder.join(&person_config_file);
        let legacy_config = config_folder.join(LEGACY_PERSON_CONFIG_FILE);
        let is_legacy_read = tokio::fs::metadata(&legacy_config)
            .await
            .is_ok_and(|metadata| metadata.is_file() && metadata.len() > 0);
        Self {
            person_config: if is_legacy_read {
                legacy_config
            } else {
                person_config
            },
            user_settings: config_folder.join(CLAUDE_USER_SETTINGS_FILE),
        }
    }
}
