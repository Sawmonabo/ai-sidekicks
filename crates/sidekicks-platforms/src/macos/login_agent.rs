//! Coordinate the account's command-line and installed desktop registrations.
//! Launch Services locates the app. Its signed agent list alone names its program.

use std::fs::{self, File};
use std::io;
use std::os::unix::process::CommandExt as _;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;

use serde::Deserialize;
use sidekicks_contracts::app_identity::{APP_BUNDLE_IDENTIFIER, DAEMON_LAUNCHD_LABEL};

use super::code_signature::verify_service_app;
use super::service_registration::{ServiceRegistration, read_launchd_list};
use crate::{LoginService, ServiceOwner, SystemServiceOwner};

// Query the invoking account, including under sudo. Do not pick an arbitrary
// copy when more than one app could own the same registered label.
const FIND_APP: &str = r#"
function run(argv) {
    ObjC.import("AppKit");
    const urls = $.NSWorkspace.sharedWorkspace.URLsForApplicationsWithBundleIdentifier(argv[0]);
    if (urls.count === 0) return "null";
    if (urls.count !== 1) throw Error("Expected one installed app.");
    return JSON.stringify(ObjC.unwrap(urls.objectAtIndex(0).path));
}
"#;

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase", deny_unknown_fields)]
struct AppAgent {
    label: String,
    bundle_program: PathBuf,
    run_at_load: bool,
}

#[derive(Deserialize)]
struct AppInfo {
    #[serde(rename = "CFBundleExecutable")]
    executable: PathBuf,
}

struct AppPrograms {
    bundle: PathBuf,
    agent: PathBuf,
}

impl ServiceRegistration {
    /// Keep desktop registration out of a command-line takeover and its rollback.
    /// Hold an existing directory, including on a first install. Root's install as
    /// the account can share its parent's hold. Never create a file as root.
    pub fn hold_registration(&self, desktop: bool) -> io::Result<File> {
        if !self.is_account_home().map_err(io::Error::other)? || (desktop && self.runs_as_root()) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let folder = File::open(self.account_home().map_err(io::Error::other)?)?;
        if desktop {
            folder.try_lock()?;
        } else {
            folder.try_lock_shared()?;
        }
        Ok(folder)
    }

    /// Read this account's signed-out choice. A different account's system
    /// service never takes ownership of this person's login session.
    pub fn login_service(&self) -> io::Result<LoginService> {
        match self.system_service_owner(None).map_err(io::Error::other)? {
            SystemServiceOwner::ThisAccount | SystemServiceOwner::ThisAccountOtherProgram => {
                if self
                    .is_system_service_turned_off()
                    .map_err(io::Error::other)?
                {
                    Ok(LoginService::TurnedOffInLoginItems)
                } else {
                    Ok(LoginService::On)
                }
            }
            _ if self.system_service_refusal().is_some() => Ok(LoginService::NotOffered),
            _ => Ok(LoginService::Off),
        }
    }

    /// Resolve an app-owned agent or its attributed system service. Refuse
    /// an unavailable or ambiguous app, a modified bundle or a path outside it.
    pub fn app_agent_program(&self) -> io::Result<Option<PathBuf>> {
        Ok(self.app_programs(false)?.map(|programs| programs.agent))
    }

    /// Resolve the signed app only when its agent or attributed service owns
    /// startup. A separate command-line installation keeps its own updater.
    /// Fails if the owner or its executable cannot be verified.
    pub fn app_update_command(&self) -> io::Result<Option<std::process::Command>> {
        let Some(programs) = self.app_programs(true)? else {
            return Ok(None);
        };
        let contents = programs.bundle.join("Contents");
        let list = contents.join("Info.plist");
        if fs::canonicalize(&list)? != list || !list.is_file() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let info = read_launchd_list::<AppInfo>(&list)
            .map_err(io::Error::other)?
            .ok_or(io::ErrorKind::NotFound)?;
        let directory = contents.join("MacOS");
        let program = directory.join(info.executable);
        if program.parent() != Some(directory.as_path())
            || fs::canonicalize(&program)? != program
            || !program.is_file()
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut command = self.account_command(&program).map_err(io::Error::other)?;
        // A second launch can promote the command owner to the regular app.
        // Leave that process outside the invoking terminal's Ctrl-C group.
        command
            .process_group(0)
            .env_remove("ELECTRON_RUN_AS_NODE")
            .env_remove("NODE_OPTIONS")
            .env_remove("ELECTRON_NO_ASAR");
        Ok(Some(command))
    }

    fn app_programs(&self, registered_only: bool) -> io::Result<Option<AppPrograms>> {
        if !self.is_account_home().map_err(io::Error::other)? {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let owner = self.owner().map_err(io::Error::other)?;
        let attributed = self.uses_app_program().map_err(io::Error::other)?;
        // A screen session may have a signed app even when launchd has no job,
        // for example after a failed takeover. A headless CLI install needs
        // no Launch Services lookup unless an existing app owns the program.
        if owner != ServiceOwner::App
            && !attributed
            && (registered_only || !self.has_screen_session().map_err(io::Error::other)?)
        {
            return Ok(None);
        }
        let answer = self
            .account_command(Path::new("/usr/bin/osascript"))
            .map_err(io::Error::other)?
            .args(["-l", "JavaScript", "-e", FIND_APP, APP_BUNDLE_IDENTIFIER])
            .stdin(Stdio::null())
            .output()?;
        if !answer.status.success() {
            return Err(io::Error::other(
                "Cannot identify the installed AI Sidekicks app.",
            ));
        }
        let Some(app) = serde_json::from_slice::<Option<PathBuf>>(&answer.stdout)? else {
            return if owner == ServiceOwner::App || (registered_only && attributed) {
                Err(io::Error::other(
                    "Could not find the installed app’s login agent.",
                ))
            } else {
                Ok(None)
            };
        };
        let app = fs::canonicalize(app)?;
        let list = app
            .join("Contents/Library/LaunchAgents")
            .join(format!("{DAEMON_LAUNCHD_LABEL}.plist"));
        if fs::canonicalize(&list)? != list || !list.is_file() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let agent = read_launchd_list::<AppAgent>(&list)
            .map_err(io::Error::other)?
            .ok_or(io::ErrorKind::NotFound)?;
        if agent.label != DAEMON_LAUNCHD_LABEL
            || !agent.run_at_load
            || !agent
                .bundle_program
                .components()
                .all(|part| matches!(part, Component::Normal(_)))
            || !agent
                .bundle_program
                .starts_with("Contents/Resources/service/bin")
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let program = app.join(agent.bundle_program);
        if fs::canonicalize(&program)? != program || !program.is_file() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        verify_service_app(&app, APP_BUNDLE_IDENTIFIER, &program)?;
        Ok(Some(AppPrograms {
            bundle: app,
            agent: program,
        }))
    }
}
