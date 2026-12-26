//! Whether a standalone Codex keeps itself current: its installer writes the build it follows into
//! `auto-update-version` only for an install of the latest release and removes the file for a
//! pinned one.

use std::io;
use std::path::Path;

use futures::future::BoxFuture;
use sidekicks_platforms::PathRules;
use sidekicks_provider::driver::install_table::ProviderInstallKind;
use sidekicks_provider::installation::{UpdatePolicy, UpdateSource};
use sidekicks_std::file::bounded_read::{FileSnapshot, read_within_ceiling};
use sidekicks_std::missing_entry::MissingEntry;

// The standalone install's marker file, under the Codex home.
const AUTO_UPDATE_VERSION_FILE: [&str; 3] = ["packages", "standalone", "auto-update-version"];

/// What the person's standalone Codex install says of its own updates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CodexSelfUpdateReading {
    /// The selected release directory name. An absent marker leaves the install pinned.
    pub(crate) auto_update_version: Option<String>,
}

/// Reads `auto-update-version` under `codex_home`, the person's own Codex folder. Fails with any
/// read failure but the file's absence.
pub(crate) async fn read_codex_self_update(
    codex_home: &Path,
) -> io::Result<CodexSelfUpdateReading> {
    let file = AUTO_UPDATE_VERSION_FILE
        .iter()
        .fold(codex_home.to_path_buf(), |path, part| path.join(part));
    // The installer writes the selected directory name verbatim, without a newline.
    let text = read_within_ceiling(&file, |path| {
        UpdateSource::require_native_path(path)?;
        let marker = FileSnapshot::read(path, 512, |_| Ok(()))?;
        String::from_utf8(marker.bytes).map_err(|_| io::ErrorKind::InvalidData.into())
    })
    .await
    .none_if_missing()?;
    Ok(CodexSelfUpdateReading {
        auto_update_version: text,
    })
}

/// Identifies the command's installer and reads the person's own update choices.
pub(crate) fn read_update(
    source: UpdateSource<'_>,
) -> BoxFuture<'_, std::io::Result<UpdatePolicy>> {
    Box::pin(async move {
        let (home, _) =
            crate::service::home::personal_home(source.login, source.home, PathRules::NATIVE);
        let standalone = home.join("packages/standalone");
        let profile = source.personal_profile(&home, &[&standalone]).await?;
        let releases =
            read_within_ceiling(&standalone.join("releases"), UpdateSource::profile_location)
                .await?;
        let mut automatic_environment = Some(Vec::new());
        let kind = if let Ok(relative) = source.path.strip_prefix(&releases) {
            let release = relative.iter().next().and_then(|name| name.to_str());
            let marker = read_codex_self_update(&home).await?.auto_update_version;
            let selected =
                read_within_ceiling(&standalone.join("current"), UpdateSource::profile_location)
                    .await?;
            let login = |key| PathRules::NATIVE.environment_value(source.login, key);
            let release = release.ok_or(io::ErrorKind::InvalidData)?;
            // An installer changes the selected release and its tracking mode.
            // Never apply it to a different explicit release or an ambiguous marker.
            if selected != releases.join(release)
                || marker.as_deref().is_some_and(|name| name != release)
                || crate::native_program::PACKAGE_MANAGER_ENVIRONMENT_NAMES
                    .iter()
                    .any(|name| login(name).is_some())
                || !matches!(login("CODEX_RELEASE"), None | Some("" | "latest"))
                || login("CODEX_UPDATE_FROM_RELEASE").is_some_and(|value| value != release)
                || login("CODEX_INSTALL_DAEMON_ONLY") == Some("1")
                || login("CODEX_INSTALL_IF_CURRENT") == Some("1")
            {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            if marker.is_some() {
                // Unknown version output cannot authorize a scheduled update or
                // turn a manual update of a tracking installation into a pin.
                let matches_version = source.version.is_some_and(|version| {
                    release
                        .strip_prefix(version)
                        .and_then(|suffix| suffix.strip_prefix('-'))
                        .is_some_and(|target| !target.is_empty())
                });
                // Codex's installer rechecks the release and marker together under
                // its installation lock. Keep explicit release and daemon choices.
                automatic_environment = matches_version.then(|| {
                    vec![
                        ("CODEX_INSTALL_IF_LATEST".to_owned(), "1".to_owned()),
                        ("CODEX_UPDATE_FROM_RELEASE".to_owned(), release.to_owned()),
                    ]
                });
                ProviderInstallKind::Native
            } else {
                automatic_environment = None;
                ProviderInstallKind::PinnedNative
            }
        } else if source.path.ancestors().any(|dir| {
            dir.ends_with("node_modules/@openai/codex")
                || dir
                    .parent()
                    .is_some_and(|parent| parent.ends_with("node_modules/@openai"))
                    && dir
                        .file_name()
                        .is_some_and(|name| name.to_string_lossy().starts_with("codex-"))
        }) {
            ProviderInstallKind::GlobalPackage
        } else {
            ProviderInstallKind::Unknown
        };
        Ok(UpdatePolicy {
            profile,
            kind,
            channel: "latest",
            manual: true,
            package_automatic: true,
            automatic_environment,
        })
    })
}

#[cfg(test)]
mod tests;
