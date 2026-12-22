//! The stable channels and companion Chrome for Testing build for this machine.

use std::path::PathBuf;

#[cfg(target_os = "macos")]
fn programs() -> impl Iterator<Item = PathBuf> {
    [
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
    ]
    .into_iter()
    .map(PathBuf::from)
}

#[cfg(target_os = "linux")]
fn programs() -> impl Iterator<Item = PathBuf> {
    [
        "/opt/google/chrome/chrome",
        "/usr/bin/google-chrome-stable",
        "/usr/bin/google-chrome",
        "/opt/microsoft/msedge/msedge",
        "/usr/bin/microsoft-edge-stable",
        "/usr/bin/microsoft-edge",
        "/usr/bin/chromium",
        "/usr/bin/chromium-browser",
    ]
    .into_iter()
    .map(PathBuf::from)
}

#[cfg(windows)]
fn programs() -> impl Iterator<Item = PathBuf> {
    use crate::windows::known_folder::{
        known_folder, native_local_application_data, program_files_folder,
    };
    use windows_sys::Win32::UI::Shell::FOLDERID_ProgramFilesX86;

    let mut folders = vec![program_files_folder()];
    for folder in [
        known_folder(&FOLDERID_ProgramFilesX86),
        native_local_application_data(),
    ] {
        match folder {
            Ok(path) => folders.push(path),
            Err(error) => tracing::warn!(
                error = &error as &dyn std::error::Error,
                "Couldn't read a browser installation folder"
            ),
        }
    }
    [
        "Google/Chrome/Application/chrome.exe",
        "Microsoft/Edge/Application/msedge.exe",
        "Chromium/Application/chrome.exe",
    ]
    .into_iter()
    .flat_map(move |program| {
        folders
            .clone()
            .into_iter()
            .map(move |folder| folder.join(program))
    })
}

/// First installed Chrome or Edge, then the distribution's Chromium. Checks files synchronously.
pub fn find_installed_browser() -> Option<PathBuf> {
    programs().find(|program| program.is_absolute() && program.is_file())
}

/// The folder name Chrome for Testing uses and the executable inside its zip.
/// Windows on Arm runs the x64 build through the system's emulation.
pub fn headless_browser_distribution() -> (&'static str, &'static str) {
    let name = if cfg!(target_os = "macos") {
        if cfg!(target_arch = "aarch64") {
            "mac-arm64"
        } else {
            "mac-x64"
        }
    } else if cfg!(windows) {
        if cfg!(target_arch = "x86") {
            "win32"
        } else {
            "win64"
        }
    } else if cfg!(target_arch = "aarch64") {
        "linux-arm64"
    } else {
        "linux64"
    };
    (
        name,
        if cfg!(windows) {
            "chrome-headless-shell.exe"
        } else {
            "chrome-headless-shell"
        },
    )
}

/// Whether Chromium dispatches keyboard editing through the system editing commands.
pub const fn browser_uses_editing_commands() -> bool {
    cfg!(target_os = "macos")
}

/// A Linux launch failure diagnosable without retrying the browser or changing system policy.
pub enum BrowserLaunchIssue {
    /// The dynamic loader named missing libraries for this distribution.
    Libraries {
        /// Playwright's system name, for example ubuntu24.04-x64.
        distribution: String,
        /// The shared objects the loader could not find.
        missing: Vec<String>,
    },
    /// The system refused creation of an unprivileged namespace.
    Sandbox {
        /// A command to show only. Installing an administrator policy is never automatic.
        install_step: String,
    },
}

/// Checks the integrity-verified browser binary on the daemon's spawner thread after a failed start.
#[cfg(target_os = "linux")]
pub fn browser_launch_issue(
    program: &std::path::Path,
    sandboxed: bool,
) -> std::io::Result<Option<BrowserLaunchIssue>> {
    let loader = std::process::Command::new("/usr/bin/ldd")
        .env_clear()
        .env("LC_ALL", "C")
        .env("PATH", "/usr/bin:/bin")
        .arg(program)
        .output()?;
    let missing: Vec<_> = String::from_utf8_lossy(&loader.stdout)
        .lines()
        .filter_map(|line| line.trim().strip_suffix(" => not found"))
        .map(ToOwned::to_owned)
        .collect();
    if !missing.is_empty() {
        let arch = if cfg!(target_arch = "aarch64") {
            "arm64"
        } else {
            "x64"
        };
        let distribution = format!(
            "{}{}-{arch}",
            sysinfo::System::distribution_id(),
            sysinfo::System::os_version().unwrap_or_default()
        );
        return Ok(Some(BrowserLaunchIssue::Libraries {
            distribution,
            missing,
        }));
    }
    if sandboxed && !crate::can_create_user_namespace()? {
        let path = program
            .to_str()
            .ok_or_else(|| std::io::Error::other("The browser path is not UTF-8."))?;
        if path.contains(['\n', '\r', '"', '\\', '*', '?', '[', ']', '{', '}']) {
            return Err(std::io::Error::other(
                "The browser path cannot be used literally in an AppArmor rule.",
            ));
        }
        let profile = format!(
            "abi <abi/4.0>,\ninclude <tunables/global>\nprofile sidekicks-browser \"{path}\" flags=(unconfined) {{\n  userns,\n}}"
        );
        let text = crate::PathRules::Posix
            .quote_shell_word(&profile)
            .expect("a POSIX shell word");
        let install_step = format!(
            "printf '%s\\n' {text} | sudo tee /etc/apparmor.d/sidekicks-browser && sudo apparmor_parser -r /etc/apparmor.d/sidekicks-browser"
        );
        return Ok(Some(BrowserLaunchIssue::Sandbox { install_step }));
    }
    Ok(None)
}

/// A launch failure here cannot be a Linux loader or user-namespace refusal.
#[cfg(not(target_os = "linux"))]
pub fn browser_launch_issue(
    _program: &std::path::Path,
    _sandboxed: bool,
) -> std::io::Result<Option<BrowserLaunchIssue>> {
    Ok(None)
}
