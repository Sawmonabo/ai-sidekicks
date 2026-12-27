//! How a provider's command is found, installed and kept current on each kind of operating system:
//! the command's names and install folders, the installer a person runs, the variables that keep
//! an installer from asking anything, and for each kind of install its update and the marker its
//! newest release's version is read from.

use std::io;
use std::str::Utf8Error;

use serde::Deserialize;
use sidekicks_contracts::provider::settings::ProviderVersion;
use sidekicks_contracts::wire::text::TextError;

use sidekicks_platforms::ProgramStart;

use crate::output_validation::is_canonical_semver;

/// Select the provider binary behind a launcher and apply its environment changes.
/// A launcher on Windows includes the script and Node chosen by its command shim.
pub type ResolveNativeProgram = fn(&mut ProgramStart, &mut Vec<(String, String)>) -> io::Result<()>;

/// How a provider's command is found, installed and updated on each kind of operating system:
/// Windows, and macOS and Linux together. `None` where the provider ships no build for that
/// system.
pub struct ProviderCommand {
    /// Select the native command for discovery and launch, when the provider ships a launcher.
    pub native_program: Option<ResolveNativeProgram>,
    /// Arguments before `--version` on every discovery and installation read.
    pub version_arguments: fn() -> Vec<String>,
    /// Identify the provider's own cloud commands from the selected build's help.
    pub cloud_help: Option<fn(&str) -> crate::cloud::CloudHelp>,
    /// Removes the provider's exact label from one line of `--version` output.
    /// A bare semantic version needs no label.
    pub version_token: fn(&str) -> Option<&str>,
    /// The installer owning a resolved command and the person's own update preferences.
    pub read_update: Option<crate::installation::ReadUpdate>,
    /// On Windows.
    pub windows: Option<ProviderCommandLookup>,
    /// On macOS and Linux.
    pub unix: Option<ProviderCommandLookup>,
}

/// Where a provider's command is looked for on one kind of operating system once the search paths
/// hold none, the names it starts by and the folders its own installer puts it in, and how it is
/// installed and updated there.
pub struct ProviderCommandLookup {
    /// The command's names, tried in order.
    pub names: &'static [&'static str],
    /// The folders the provider's own installer puts its command in, searched in order.
    pub install_folders: &'static [InstallFolder],
    /// The command a person runs to install the provider, as the provider gives it, which the
    /// install runs and a failed install shows.
    pub installer: &'static str,
    /// The variables, each with its value, that the installer and every update run carry so
    /// neither waits on input.
    pub non_interactive: &'static [(&'static str, &'static str)],
    /// How an install of each kind the kind reader places updates and where its newest version is
    /// read, each kind once and `Unknown` never among them.
    pub kinds: &'static [InstallKindUpdate],
    /// How an install updates whose kind is `Unknown` or not in `kinds`: its kind is `Unknown`.
    pub unknown: InstallKindUpdate,
}

/// A folder a provider's installer puts its command in: path components under a base folder the
/// platforms crate finds for the person, so no descriptor holds a separator.
pub struct InstallFolder {
    /// The folder the components are under.
    pub base: InstallFolderBase,
    /// The components below `base`, outermost first.
    pub components: &'static [&'static str],
}

/// The folder an install folder sits under, which the platforms crate finds for the person.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstallFolderBase {
    /// The person's home folder.
    Home,
    /// The person's own programs folder, which Windows has and macOS and Linux do not.
    UserPrograms,
}

/// How a provider's command came to be on the computer, which decides how it updates and where
/// its newest version is read; the kind reader and the update run share it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderInstallKind {
    /// The provider's own installer, following its newest release.
    Native,
    /// The provider's own installer, held at the release it installed.
    PinnedNative,
    /// A global package of a JavaScript package manager: npm, bun or pnpm.
    GlobalPackage,
    /// A Homebrew cask, by its name.
    HomebrewCask(&'static str),
    /// A `WinGet` package.
    WinGet,
    /// A Debian package from apt.
    Dpkg,
    /// An RPM package from dnf.
    Rpm,
    /// An Alpine package from apk.
    Apk,
    /// An install the kind reader cannot place.
    Unknown,
}

/// How an install of one kind updates, and where the version it would update to is read.
pub struct InstallKindUpdate {
    /// The kind of install.
    pub kind: ProviderInstallKind,
    /// Its update.
    pub command: ProviderUpdateCommand,
    /// Where its newest release's version is read.
    pub marker: LatestVersionMarker,
}

/// The update an install of one kind takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderUpdateCommand {
    /// The provider's own command, where the provider check found it, run with these arguments.
    OwnCommand(&'static [&'static str]),
    /// Another program, by its name, then its arguments.
    Program(&'static [&'static str]),
    /// The family's installer run again with its non-interactive variables and `release_variable`
    /// set to the version the marker reads, so the install stays held at a release.
    InstallerAtRelease {
        /// The variable naming the release the installer installs.
        release_variable: &'static str,
    },
    /// A command the person runs themselves, shown and never run, since it needs an
    /// administrator's rights.
    Shown(&'static str),
}

/// Where the newest release's version for one kind of install is read, and how its answer is read,
/// so no other code knows a marker's format.
pub struct LatestVersionMarker {
    /// The marker's address.
    pub address: LatestVersionAddress,
    /// Reads the answer's body as the version it names. Fails as [`LatestVersionReadError`] says.
    pub read_version: fn(&[u8]) -> Result<ProviderVersion, LatestVersionReadError>,
}

/// A marker's address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LatestVersionAddress {
    /// One address.
    Fixed(&'static str),
    /// One address per release channel: this text, then the channel's own word, such as `latest`
    /// or `stable`.
    PerChannel(&'static str),
}

/// Why a marker's answer could not be read as a version.
#[derive(Debug, thiserror::Error)]
pub enum LatestVersionReadError {
    /// The answer is not UTF-8 text.
    #[error("the answer is not UTF-8 text")]
    NotText(#[source] Utf8Error),
    /// The answer is not the JSON the marker sends.
    #[error("the answer is not the marker's JSON")]
    NotJson(#[source] serde_json::Error),
    /// The release tag does not start the way the provider's tags start.
    #[error("the release tag is not one the provider writes")]
    UnknownTag,
    /// The text the answer names is not a canonical semantic version, such as a captive portal's
    /// page.
    #[error("the answer's version is not a semantic version")]
    NotSemanticVersion,
    /// The version the answer names is no provider version.
    #[error("the answer's version is not a provider version")]
    NotVersion(#[source] TextError),
}

/// Reads a Homebrew cask's API answer as the cask's `version`. Fails when the answer is not a
/// cask's JSON or its version is no canonical semantic version.
pub fn read_homebrew_cask_version(body: &[u8]) -> Result<ProviderVersion, LatestVersionReadError> {
    let cask: HomebrewCask =
        serde_json::from_slice(body).map_err(LatestVersionReadError::NotJson)?;
    read_marker_version(&cask.version)
}

/// `text`, a marker's version, as a provider version, the one check every marker's read ends in.
/// Fails when it is not a canonical semantic version.
pub fn read_marker_version(text: &str) -> Result<ProviderVersion, LatestVersionReadError> {
    if !is_canonical_semver(text) {
        return Err(LatestVersionReadError::NotSemanticVersion);
    }
    ProviderVersion::new(text.to_owned()).map_err(LatestVersionReadError::NotVersion)
}

// The one member of a Homebrew cask's API answer the marker reads.
#[derive(Deserialize)]
struct HomebrewCask {
    version: String,
}

#[cfg(test)]
mod tests {
    use super::{LatestVersionReadError, read_homebrew_cask_version};

    // A cask's answer reads as its `version`, not its token, and a version that is no semantic
    // version is refused. Killed by a read of another member or a dropped semantic-version check.
    #[test]
    fn homebrew_cask_answer_reads_as_its_version() {
        let body = br#"{"token": "codex", "name": ["Codex"], "version": "0.166.0"}"#;
        let version = read_homebrew_cask_version(body).expect("a cask's answer reads");
        assert_eq!(version.as_str(), "0.166.0");
        assert!(matches!(
            read_homebrew_cask_version(br#"{"version": "OK"}"#),
            Err(LatestVersionReadError::NotSemanticVersion)
        ));
    }
}
