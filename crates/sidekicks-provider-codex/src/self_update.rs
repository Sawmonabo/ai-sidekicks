//! Whether a standalone Codex keeps itself current: its installer writes the build it follows into
//! `auto-update-version` only for an install of the latest release and removes the file for a
//! pinned one.

use std::io;
use std::path::{Path, PathBuf};

use futures::future::BoxFuture;
use serde::de::{Deserializer, IgnoredAny, MapAccess, Visitor};
use sidekicks_platforms::{PathRules, PerSystem, real_path};
use sidekicks_provider::driver::install_table::ProviderInstallKind;
use sidekicks_provider::installation::{PackageCommand, UpdatePolicy, UpdateSource};
use sidekicks_std::file::bounded_read::{FileSnapshot, read_within_ceiling};
use sidekicks_std::missing_entry::MissingEntry;

use crate::native_program::{PackageManager, contains_launcher, is_vite_plus_install};

// The standalone install's marker file, under the Codex home.
const AUTO_UPDATE_VERSION_FILE: [&str; 3] = ["packages", "standalone", "auto-update-version"];

/// Codex prepends bundled tools before starting the installer. Resolve the native
/// executable's package, including a macOS application bundle or Windows root entry.
pub(crate) fn package_path(program: &Path) -> io::Result<Option<PathBuf>> {
    const METADATA: &str = "codex-package.json";
    let folder = program.parent().ok_or(io::ErrorKind::InvalidInput)?;
    if PathRules::NATIVE == PathRules::Windows {
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Layout {
            layout_version: u64,
            entrypoint: String,
        }
        let file = folder.join(METADATA);
        UpdateSource::require_native_path(&file)?;
        if let Some(snapshot) =
            FileSnapshot::read(&file, 64 * 1024, |_| Ok(())).none_if_missing()?
            && let Ok(layout) = serde_json::from_slice::<Layout>(&snapshot.bytes)
            && layout.layout_version == 1
            && program.file_name() == Some(layout.entrypoint.as_ref())
        {
            return Ok(Some(folder.join("codex-path")));
        }
    }
    let root = if folder.ends_with("bin") || folder.ends_with("codex-resources") {
        folder.parent()
    } else if folder.ends_with("CodexCLI.app/Contents/MacOS") {
        folder.ancestors().nth(3)
    } else {
        None
    };
    let Some(root) = root else {
        return Ok(None);
    };
    let metadata = root.join(METADATA);
    let bin = root.join("bin");
    UpdateSource::require_native_path(&metadata)?;
    UpdateSource::require_native_path(&bin)?;
    Ok((metadata.is_file() && bin.is_dir()).then(|| root.join("codex-path")))
}

// Codex selects brew for any non-standalone executable under either prefix
// on macOS. It doesn't require the executable to be an installed cask.
const BREW_PREFIXES: PerSystem<&[&str]> = PerSystem {
    macos: &["/opt/homebrew", "/usr/local"],
    linux: &[],
    windows: &[],
};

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
        String::from_utf8(marker.bytes)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error.utf8_error()))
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
            let profile = source
                .personal_profile(&home, &[&standalone, &root])
                .await?;
            let installer = global_owner(source, manager, &root).await?;
            let owned = installer.is_some();
            return Ok(UpdatePolicy {
                profile,
                installer,
                kind: if owned {
                    ProviderInstallKind::GlobalPackage
                } else {
                    ProviderInstallKind::Unknown
                },
                channel: "latest",
                manual: owned,
                package_automatic: owned,
                automatic_environment: owned.then(Vec::new),
            });
        }
        let profile = source.personal_profile(&home, &[&standalone]).await?;
        let releases =
            read_within_ceiling(&standalone.join("releases"), UpdateSource::profile_location)
                .await?;
        let mut automatic_environment = Some(Vec::new());
        let mut installer = None;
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
            if BREW_PREFIXES
                .native()
                .iter()
                .any(|prefix| source.path.starts_with(prefix))
            {
                installer = Some(brew_owner(source).await?);
            }
            ProviderInstallKind::Unknown
        };
        Ok(UpdatePolicy {
            profile,
            installer,
            kind,
            channel: "latest",
            manual: true,
            package_automatic: true,
            automatic_environment,
        })
    })
}

// A binary copied under a Homebrew prefix will still ask Codex to upgrade
// the cask. Require the active cask link and the Caskroom of the selected brew.
async fn brew_owner(source: UpdateSource<'_>) -> io::Result<PackageCommand> {
    let root = source
        .path
        .ancestors()
        .find(|folder| folder.ends_with("Caskroom/codex"))
        .ok_or(io::ErrorKind::PermissionDenied)?;
    let (installer, report) = source
        .package_report("brew", &["--caskroom"], Path::new("/"))
        .await?;
    let caskroom = Path::new(single_line(&report)?);
    let selected = source.path.to_owned();
    let expected = root.to_owned();
    read_within_ceiling(caskroom, move |caskroom| {
        UpdateSource::require_native_path(caskroom)?;
        let prefix = caskroom.parent().ok_or(io::ErrorKind::InvalidData)?;
        let command = prefix.join("bin/codex");
        UpdateSource::require_native_path(&command)?;
        if real_path(caskroom)?.join("codex") != expected || real_path(&command)? != selected {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(())
    })
    .await?;
    Ok(installer)
}

fn single_line(report: &[u8]) -> io::Result<&str> {
    let mut lines = std::str::from_utf8(report)
        .map_err(io::Error::other)?
        .lines();
    let line = lines.next().ok_or(io::ErrorKind::InvalidData)?;
    if !Path::new(line).is_absolute() || lines.next().is_some() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(line)
}

// A launcher says which manager Codex will run, never whether it will replace
// this installation. Ask in the same project-free directory as `codex update`.
async fn global_owner(
    source: UpdateSource<'_>,
    manager: PackageManager,
    root: &Path,
) -> io::Result<Option<PackageCommand>> {
    let rules = PathRules::NATIVE;
    if !root.ends_with("node_modules/@openai/codex") {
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
        let (manager_command, bin) = source
            .package_report("pnpm", &["bin", "-g"], folder)
            .await?;
        if manager_command != program
            || source.command_path.parent() != Some(Path::new(single_line(&bin)?))
        {
            return Ok(None);
        }
        modules
    } else if manager == PackageManager::Bun {
        let text = std::str::from_utf8(&report).map_err(io::Error::other)?;
        let (install, _) = text
            .lines()
            .next()
            .ok_or(io::ErrorKind::InvalidData)?
            .rsplit_once(" node_modules (")
            .ok_or(io::ErrorKind::InvalidData)?;
        Path::new(install).join("node_modules")
    } else {
        PathBuf::from(single_line(&report)?)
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
            Ok(real_path(modules)?.join("@openai/codex") == selected)
        }
    })
    .await?;
    Ok(owned.then_some(program))
}

// Ignore every dependency value. Only membership matters for an update.
#[derive(Default)]
struct GroupMembers {
    codex: bool,
    other: bool,
}

impl<'de> serde::Deserialize<'de> for GroupMembers {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Members;

        impl<'de> Visitor<'de> for Members {
            type Value = GroupMembers;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("an object of installed packages")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut members = GroupMembers::default();
                while let Some((name, _)) = map.next_entry::<String, IgnoredAny>()? {
                    if name == "@openai/codex" {
                        members.codex = true;
                    } else {
                        members.other = true;
                    }
                }
                Ok(members)
            }
        }

        deserializer.deserialize_map(Members)
    }
}

// pnpm add -g replaces a whole install group. Only a group containing
// Codex alone can be updated without removing another global tool.
fn pnpm_modules(report: &[u8]) -> io::Result<Option<PathBuf>> {
    #[derive(serde::Deserialize)]
    struct Group {
        path: PathBuf,
        #[serde(default)]
        dependencies: GroupMembers,
    }
    let groups: Vec<Group> = serde_json::from_slice(report).map_err(io::Error::other)?;
    let mut owners = groups.into_iter().filter(|group| group.dependencies.codex);
    let Some(owner) = owners.next() else {
        return Ok(None);
    };
    Ok((owners.next().is_none() && !owner.dependencies.other)
        .then(|| owner.path.join("node_modules")))
}

// Vite+ owns global packages under its own data directory. A record found
// in an arbitrary ancestor can select the launcher but cannot grant updates.
async fn vite_owner(source: UpdateSource<'_>, root: &Path) -> io::Result<Option<PackageCommand>> {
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
    if !owned {
        return Ok(None);
    }
    source.package_command("vp").await.map(Some)
}

#[cfg(test)]
mod tests;
