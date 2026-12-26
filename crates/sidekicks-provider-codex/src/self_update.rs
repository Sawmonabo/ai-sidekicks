//! Whether a standalone Codex keeps itself current: its installer writes the build it follows into
//! `auto-update-version` only for an install of the latest release and removes the file for a
//! pinned one.

use std::io;
use std::path::Path;

use futures::future::BoxFuture;
use sidekicks_platforms::PathRules;
use sidekicks_provider::driver::install_table::ProviderInstallKind;
use sidekicks_provider::installation::{UpdatePolicy, UpdateSource};
use sidekicks_std::file::real_location::resolve_real_location;
use sidekicks_std::missing_entry::MissingEntry;

// The standalone install's marker file, under the Codex home.
const AUTO_UPDATE_VERSION_FILE: [&str; 3] = ["packages", "standalone", "auto-update-version"];

/// What the person's standalone Codex install says of its own updates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CodexSelfUpdateReading {
    /// The build named in `auto-update-version`, trimmed; `None` where the file is absent, which
    /// leaves a standalone install pinned.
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
    let text = tokio::fs::read_to_string(&file).await.none_if_missing()?;
    Ok(CodexSelfUpdateReading {
        auto_update_version: text.map(|text| text.trim().to_owned()),
    })
}

/// Identifies the command's installer and reads the person's own update choices.
pub(crate) fn read_update(
    source: UpdateSource<'_>,
) -> BoxFuture<'_, std::io::Result<UpdatePolicy>> {
    Box::pin(async move {
        let (home, _) =
            crate::service::home::personal_home(source.login, source.home, PathRules::NATIVE);
        let releases = resolve_real_location(&home.join("packages/standalone/releases")).await?;
        let kind = if source.path.starts_with(releases) {
            if read_codex_self_update(&home)
                .await?
                .auto_update_version
                .is_some()
            {
                ProviderInstallKind::Native
            } else {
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
            kind,
            channel: "latest",
            automatic: kind != ProviderInstallKind::PinnedNative,
        })
    })
}

#[cfg(test)]
mod tests;
