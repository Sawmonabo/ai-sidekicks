//! The person's analytics and feedback choices for Codex service launches.

use std::error::Error;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::config_read::{CODEX_CONFIG_FILE_NAME, CodexConfigFileError, read_codex_config_file};

const ANALYTICS_TABLE: &str = "analytics";
const FEEDBACK_TABLE: &str = "feedback";
const ENABLED_KEY: &str = "enabled";

/// Each privacy switch is absent if missing or mistyped in the person's Codex configuration.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CodexPrivacyReading {
    analytics_enabled: Option<bool>,
    feedback_enabled: Option<bool>,
}

/// Reads each valid privacy choice from the person's own `config.toml` before launch.
/// An absent, unreadable or unparsable file supplies no overrides.
pub(crate) async fn read_codex_privacy(personal_home: &Path) -> CodexPrivacyReading {
    let path = personal_home.join(CODEX_CONFIG_FILE_NAME);
    read_privacy_switches(&path).await.unwrap_or_else(|error| {
        tracing::warn!(
            error = &error as &(dyn Error + 'static),
            "the person's Codex privacy choices were not read, so none is passed to the start"
        );
        CodexPrivacyReading::default()
    })
}

impl CodexPrivacyReading {
    /// Carries explicit choices into the launch and leaves unset switches to Codex.
    pub(crate) fn config_overrides(self) -> Vec<String> {
        [
            (ANALYTICS_TABLE, self.analytics_enabled),
            (FEEDBACK_TABLE, self.feedback_enabled),
        ]
        .into_iter()
        .filter_map(|(table, value)| {
            value.map(|is_enabled| format!("{table}.{ENABLED_KEY}={is_enabled}"))
        })
        .collect()
    }
}

async fn read_privacy_switches(path: &Path) -> Result<CodexPrivacyReading, CodexConfigFileError> {
    let Some(config) = read_codex_config_file(path).await? else {
        return Ok(CodexPrivacyReading::default());
    };
    let mistyped = |key: String| {
        let error = CodexConfigFileError::Mistyped {
            path: path.to_path_buf(),
            key,
        };
        tracing::warn!(
            error = &error as &(dyn Error + 'static),
            "skipping a mistyped Codex privacy setting"
        );
        None
    };
    let switch = |table_name: &str| {
        let Some(table) = config.get(table_name)?.as_table() else {
            return mistyped(table_name.to_owned());
        };
        table
            .get(ENABLED_KEY)?
            .as_bool()
            .or_else(|| mistyped(format!("{table_name}.{ENABLED_KEY}")))
    };
    Ok(CodexPrivacyReading {
        analytics_enabled: switch(ANALYTICS_TABLE),
        feedback_enabled: switch(FEEDBACK_TABLE),
    })
}

#[cfg(test)]
mod tests;
