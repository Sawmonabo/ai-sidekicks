//! What a process on an account's home holds over the copy of the person's own settings there,
//! which it reads as its user settings: the account's own sign-in, routing and folders, each such
//! variable set to the process's own value or `""`, and no sign-in or routing helper; none of the
//! person's telemetry settings, each one the copy sets canceled where the app sets none; none of
//! the plugins the copy enables; and Claude Code's own Remote Control off. The copy's privacy
//! switches, retention and every other setting are left as the person set them.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::Path;

use serde::{Serialize, Serializer};
use serde_json::{Map, Value};
use sidekicks_platforms::PathRules;

use crate::DESCRIPTOR;
use crate::session::rules::CLAUDE_USER_SETTINGS_FILE;
use crate::session::settings_file::{ClaudeSettingsReadError, read_claude_settings_file};
use crate::spawn::environment::{CLAUDE_SIGN_IN_AND_ROUTING_VARIABLES, is_claude_telemetry_name};
use crate::spawn::settings::ClaudeSpawnSettings;

// The settings key of the variables Claude Code sets inside the process.
const ENV_KEY: &str = "env";

// The settings key mapping each plugin id to whether it is on.
const ENABLED_PLUGINS_KEY: &str = "enabledPlugins";

/// The top-level settings that keep a process on its account: no helper of the person's signs it
/// in or routes it, Claude Code's own Remote Control is off, and every plugin the person's copy
/// enables is off.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ClaudeAccountPins {
    /// No API key helper.
    api_key_helper: NoCommand,
    /// No Amazon Bedrock credential refresh.
    aws_auth_refresh: NoCommand,
    /// No Amazon Bedrock credential export.
    aws_credential_export: NoCommand,
    /// No Google Cloud credential refresh.
    gcp_auth_refresh: NoCommand,
    /// Remote Control never connects at start.
    remote_control_at_startup: bool,
    /// Remote Control refused.
    disable_remote_control: bool,
    /// Each plugin the copy enables, off.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    enabled_plugins: BTreeMap<String, bool>,
}

// No command, written as `""`, which Claude Code reads as none.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct NoCommand;

impl ClaudeSpawnSettings {
    /// Pins a process started in `environment` on `account_home` to that account over the person's
    /// settings copy there, as [`Self::pin_to_account`] does. Fails as the copy cannot be read.
    pub(crate) async fn pin_to_account_home(
        &mut self,
        environment: &[(String, String)],
        account_home: &Path,
    ) -> Result<(), ClaudeSettingsReadError> {
        let copy_file = account_home.join(CLAUDE_USER_SETTINGS_FILE);
        let copy = read_claude_settings_file(&copy_file)
            .await
            .map_err(|failure| ClaudeSettingsReadError {
                path: copy_file,
                failure,
            })?;
        self.pin_to_account(environment, copy.as_ref());
        Ok(())
    }

    // Pins a process started in `environment` to its account over `copy`, the person's settings
    // copy, `None` where it holds no settings object: each sign-in, routing and folder variable set
    // to its value in `environment` or `""`, each telemetry name the copy sets left to the
    // telemetry switches or `""`, and the account's top-level pins.
    fn pin_to_account(
        &mut self,
        environment: &[(String, String)],
        copy: Option<&Map<String, Value>>,
    ) {
        for name in CLAUDE_SIGN_IN_AND_ROUTING_VARIABLES
            .iter()
            .chain(DESCRIPTOR.credential_home_environment_names)
        {
            let value = PathRules::NATIVE
                .environment_value(environment, name)
                .unwrap_or_default();
            self.env.insert(Cow::Borrowed(*name), value.to_owned());
        }
        let copy_entry = |key: &str| {
            copy.and_then(|copy| copy.get(key))
                .and_then(Value::as_object)
        };
        for name in copy_entry(ENV_KEY).into_iter().flat_map(Map::keys) {
            if is_claude_telemetry_name(name) {
                self.env.entry(Cow::Owned(name.clone())).or_default();
            }
        }
        let enabled_plugins = copy_entry(ENABLED_PLUGINS_KEY)
            .into_iter()
            .flatten()
            .filter(|(_id, is_on)| is_on.as_bool() == Some(true))
            .map(|(id, _is_on)| (id.clone(), false))
            .collect();
        self.account_pins = Some(ClaudeAccountPins {
            api_key_helper: NoCommand,
            aws_auth_refresh: NoCommand,
            aws_credential_export: NoCommand,
            gcp_auth_refresh: NoCommand,
            remote_control_at_startup: false,
            disable_remote_control: true,
            enabled_plugins,
        });
    }
}

impl Serialize for NoCommand {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str("")
    }
}
