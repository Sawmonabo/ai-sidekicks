//! Whether a standalone Codex keeps itself current: its installer writes the build it follows into
//! `auto-update-version` only for an install of the latest release and removes the file for a
//! pinned one.

use std::io;
use std::path::{Path, PathBuf};

use futures::future::BoxFuture;
use sidekicks_platforms::PathRules;
use sidekicks_provider::driver::install_table::ProviderInstallKind;
use sidekicks_provider::installation::{UpdatePolicy, UpdateSource};
use sidekicks_std::file::bounded_read::{FileSnapshot, read_within_ceiling};
use sidekicks_std::missing_entry::MissingEntry;

use crate::native_program::{PackageManager, contains_launcher, is_vite_plus_install};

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
        if let Some((manager, root)) = PackageManager::selected(source).await? {
            let owner = global_owner(source, manager, &root).await?;
            let mut paths = vec![standalone.as_path(), root.as_path()];
            paths.extend(owner.iter().map(PathBuf::as_path));
            let profile = source.personal_profile(&home, &paths).await?;
            return Ok(UpdatePolicy {
                profile,
                kind: if owner.is_some() {
                    ProviderInstallKind::GlobalPackage
                } else {
                    ProviderInstallKind::Unknown
                },
                channel: "latest",
                manual: owner.is_some(),
                package_automatic: owner.is_some(),
                automatic_environment: owner.map(|_| Vec::new()),
            });
        }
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
        } else {
            // A direct vendor binary or a project shim has no verified global owner.
            if [source.path, source.command_path]
                .into_iter()
                .any(|path| path.ancestors().any(|dir| dir.ends_with("node_modules")))
            {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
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

// A launcher says which manager Codex will run, never whether it will replace
// this installation. Ask in the same project-free directory as `codex update`.
async fn global_owner(
    source: UpdateSource<'_>,
    manager: PackageManager,
    root: &Path,
) -> io::Result<Option<PathBuf>> {
    let rules = PathRules::NATIVE;
    let path = rules
        .environment_value(source.login, "PATH")
        .unwrap_or_default();
    if !root.ends_with("node_modules/@openai/codex")
        || path.split(rules.search_path_separator()).any(|entry| {
            !Path::new(entry).is_absolute() || Path::new(entry).ends_with("node_modules/.bin")
        })
    {
        return Ok(None);
    }
    let (name, arguments): (&str, &[&str]) = match manager {
        PackageManager::Npm => {
            if rules == PathRules::Posix && !root.ends_with("lib/node_modules/@openai/codex") {
                return Ok(None);
            }
            ("npm", &["root", "-g"])
        }
        PackageManager::Bun => ("bun", &["pm", "ls", "-g"]),
        PackageManager::Pnpm => ("pnpm", &["list", "-g", "--json"]),
        PackageManager::VitePlus => return vite_owner(source, root).await,
    };
    let scratch = match rules {
        PathRules::Posix => None,
        PathRules::Windows => Some(tokio::task::spawn_blocking(tempfile::tempdir).await??),
    };
    let folder = scratch
        .as_ref()
        .map_or(Path::new("/"), tempfile::TempDir::path);
    let (program, report) = source.package_report(name, arguments, folder).await?;
    let modules = if manager == PackageManager::Pnpm {
        let Some(modules) = pnpm_modules(&report)? else {
            return Ok(None);
        };
        // A local installation can link to exactly the same store entry.
        // Its command must not authorize a change to the global install.
        let (manager_path, bin) = source
            .package_report("pnpm", &["bin", "-g"], folder)
            .await?;
        let bin = std::str::from_utf8(&bin).map_err(io::Error::other)?;
        if manager_path != program
            || source.command_path.parent() != Some(Path::new(bin.trim_end_matches(['\r', '\n'])))
        {
            return Ok(None);
        }
        modules
    } else {
        let text = std::str::from_utf8(&report).map_err(io::Error::other)?;
        let mut lines = text.lines();
        let line = lines.next().ok_or(io::ErrorKind::InvalidData)?;
        if manager == PackageManager::Bun {
            let (install, _) = line
                .rsplit_once(" node_modules (")
                .ok_or(io::ErrorKind::InvalidData)?;
            Path::new(install).join("node_modules")
        } else if lines.next().is_none() {
            PathBuf::from(line)
        } else {
            return Err(io::ErrorKind::InvalidData.into());
        }
    };
    if !modules.is_absolute() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let selected = root.to_owned();
    let owned = read_within_ceiling(&modules, move |modules| {
        UpdateSource::require_native_path(modules)?;
        if manager == PackageManager::Pnpm {
            Ok(contains_launcher(modules, &selected))
        } else {
            // A global link to a local checkout is not an installation the
            // manager can replace in place.
            Ok(sidekicks_platforms::real_path(modules)?.join("@openai/codex") == selected)
        }
    })
    .await?;
    Ok(owned.then_some(program))
}

// pnpm add -g replaces a whole install group. Only a group containing
// Codex alone can be updated without removing another global tool.
fn pnpm_modules(report: &[u8]) -> io::Result<Option<PathBuf>> {
    #[derive(serde::Deserialize)]
    struct Group {
        path: PathBuf,
        #[serde(default)]
        dependencies: std::collections::HashMap<String, serde::de::IgnoredAny>,
    }
    let groups: Vec<Group> = serde_json::from_slice(report).map_err(io::Error::other)?;
    let mut owners = groups
        .into_iter()
        .filter(|group| group.dependencies.contains_key("@openai/codex"));
    let Some(owner) = owners.next() else {
        return Ok(None);
    };
    Ok((owners.next().is_none() && owner.dependencies.len() == 1)
        .then(|| owner.path.join("node_modules")))
}

// Vite+ owns global packages under its own data directory. A record found
// in an arbitrary ancestor can select the launcher but cannot grant updates.
async fn vite_owner(source: UpdateSource<'_>, root: &Path) -> io::Result<Option<PathBuf>> {
    let rules = PathRules::NATIVE;
    let variable = |name| {
        rules
            .environment_value(source.login, name)
            .map(PathBuf::from)
    };
    let legacy = source.home.join(".vite-plus");
    let data = if let Some(home) = variable("VP_HOME") {
        home
    } else if read_within_ceiling(&legacy.join("current"), |path| {
        UpdateSource::require_native_path(path)?;
        Ok(std::fs::symlink_metadata(path)
            .none_if_missing()?
            .is_some_and(|metadata| metadata.is_symlink()))
    })
    .await?
    {
        legacy
    } else if ["VP_DATA_DIR", "VP_BIN_DIR", "VP_CACHE_DIR"]
        .iter()
        .any(|name| variable(name).is_some())
    {
        if !["VP_BIN_DIR", "VP_CACHE_DIR"]
            .iter()
            .all(|name| variable(name).is_some_and(|path| path.is_absolute()))
        {
            return Ok(None);
        }
        variable("VP_DATA_DIR").ok_or(io::ErrorKind::InvalidInput)?
    } else {
        match rules {
            PathRules::Posix => variable("XDG_DATA_HOME")
                .filter(|path| path.is_absolute())
                .unwrap_or_else(|| source.home.join(".local/share"))
                .join("vite-plus"),
            PathRules::Windows => variable("LOCALAPPDATA")
                .ok_or(io::ErrorKind::NotFound)?
                .join("vite-plus/data"),
        }
    };
    if !data.is_absolute() {
        return Ok(None);
    }
    let packages = data.join("packages");
    let selected = root.to_owned();
    let owned = read_within_ceiling(&packages, move |packages| {
        Ok(is_vite_plus_install(packages, &selected))
    })
    .await?;
    Ok(owned.then_some(packages))
}

#[cfg(test)]
mod tests;
