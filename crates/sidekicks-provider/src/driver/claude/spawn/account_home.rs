//! The retention an account home the app manages keeps: `cleanupPeriodDays` in its own
//! `settings.json`, because Claude Code's cleanup judges every file in the home by its age,
//! whatever process wrote it. The person's own Claude Code home is never written.

use std::path::Path;

use serde_json::Value;

use crate::driver::claude::session::rules::CLAUDE_USER_SETTINGS_FILE;
use crate::driver::claude::session::settings_file::{
    ClaudeSettingsFileError, hold_settings_file, read_settings_file, set_settings_value,
    write_settings_file,
};
use crate::driver::claude::spawn::settings::{
    CLAUDE_CLEANUP_PERIOD_DAYS, CLAUDE_CLEANUP_PERIOD_SETTING,
};

/// The mode of an account home's settings file, which the person alone reads.
pub(crate) const CLAUDE_HOME_SETTINGS_MODE: u32 = 0o600;

/// Sets `cleanupPeriodDays` in the `settings.json` of the account home at `config_folder` to
/// [`CLAUDE_CLEANUP_PERIOD_DAYS`], every other byte kept, and writes nothing when it already holds
/// it. Fails as the file cannot be read or written, or is refused as not a strict JSON object.
pub(crate) async fn write_claude_home_retention(
    config_folder: &Path,
) -> Result<(), ClaudeSettingsFileError> {
    let file = config_folder.join(CLAUDE_USER_SETTINGS_FILE);
    let hold = hold_settings_file(&file).await?;
    let text = read_settings_file(&hold, &file).await?;
    let retention = Value::from(CLAUDE_CLEANUP_PERIOD_DAYS);
    if let Some(edited) = set_settings_value(
        &file,
        text.as_deref(),
        CLAUDE_CLEANUP_PERIOD_SETTING,
        &retention,
    )? {
        write_settings_file(&hold, &file, edited, CLAUDE_HOME_SETTINGS_MODE).await?;
    }
    Ok(())
}
