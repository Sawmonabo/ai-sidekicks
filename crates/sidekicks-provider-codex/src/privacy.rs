//! The person's own privacy choices in their Codex configuration, which every account the app
//! manages starts with, so a managed account never collects what the person turned off.

use std::error::Error;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::config_read::{CODEX_CONFIG_FILE_NAME, CodexConfigFileError, read_codex_config_file};

// The two tables the read takes, and the switch each holds; every other table and key is left
// unread.
const ANALYTICS_TABLE: &str = "analytics";
const FEEDBACK_TABLE: &str = "feedback";
const ENABLED_KEY: &str = "enabled";

/// The two privacy switches the person's own Codex configuration sets; `None` where it sets none.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CodexPrivacyReading {
    analytics_enabled: Option<bool>,
    feedback_enabled: Option<bool>,
}

/// Reads the privacy choices in `config.toml` under `personal_home`, the person's own Codex folder;
/// a file that is absent sets none. A file this read cannot take, unreadable, not TOML or with a
/// privacy table or switch of another type, sets none either and fails nothing, so Codex starts
/// on it as it would alone and says its own refusal; why is logged, naming the file, never its
/// text.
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

// The switches the file at `path` sets, or why the file cannot be taken whole.
async fn read_privacy_switches(path: &Path) -> Result<CodexPrivacyReading, CodexConfigFileError> {
    let Some(config) = read_codex_config_file(path).await? else {
        return Ok(CodexPrivacyReading::default());
    };
    let mistyped = |key: String| CodexConfigFileError::Mistyped {
        path: path.to_path_buf(),
        key,
    };
    let switch = |table_name: &str| -> Result<Option<bool>, CodexConfigFileError> {
        let Some(table) = config.get(table_name) else {
            return Ok(None);
        };
        let Some(table) = table.as_table() else {
            return Err(mistyped(table_name.to_owned()));
        };
        table.get(ENABLED_KEY).map_or(Ok(None), |value| {
            value
                .as_bool()
                .map(Some)
                .ok_or_else(|| mistyped(format!("{table_name}.{ENABLED_KEY}")))
        })
    };
    Ok(CodexPrivacyReading {
        analytics_enabled: switch(ANALYTICS_TABLE)?,
        feedback_enabled: switch(FEEDBACK_TABLE)?,
    })
}

impl CodexPrivacyReading {
    /// The `key=value` switches that carry each choice the person set into a service's start, as
    /// read; none for a choice left unset, so Codex's own default stands there.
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

#[cfg(test)]
mod tests;
