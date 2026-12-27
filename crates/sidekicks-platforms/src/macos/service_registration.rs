//! The service's login agent on macOS: a property list in `~/Library/LaunchAgents` named for the
//! service's launchd label, loaded into the person's login session through `/bin/launchctl`, and
//! whether the person turned it off in the login items. Only `launchctl`'s exit status is read for
//! the agent, never its printed text, which Apple says is no interface. Under `sudo` every step
//! acts for the account that ran `sudo`: its user id from `SUDO_UID` and its home from the user
//! database, since `sudo` may keep or replace `HOME`.

use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, Read as _};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::Duration;

use nix::unistd::{Uid, User, fchown, geteuid};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sidekicks_contracts::app_identity::DAEMON_LAUNCHD_LABEL;
use sidekicks_contracts::daemon::lifecycle::{DAEMON_KILL_GRACE_MS, DAEMON_STOP_DRAIN_BOUND_MS};

use crate::macos::access_control_list::{FolderRights, grants_others};
use crate::macos::login_items::{LoginItemStatus, LoginItemStatusError, read_login_item_status};
use crate::service_registration::{ServiceInstall, ServiceOwner, ServiceRegistrationError};
use crate::{
    ConditionalWrite, FileFacts, HeldFolder, current_user_id, file_facts_of,
    write_file_atomically_while,
};

// The service manager, by its full path so no `PATH` entry stands in for it.
const LAUNCHCTL_PROGRAM: &str = "/bin/launchctl";

/// An absent service in an existing domain, as answered by `launchctl print`.
/// The separate `bootout` command uses ESRCH for a service already gone.
pub(crate) const PRINT_NO_SERVICE_STATUS: i32 = 113;

// The account has no GUI login domain. Permission failures and signals
// never establish that the user is logged out.
const PRINT_NO_DOMAIN_STATUS: i32 = 112;

// The program a run with root's rights starts a program as the account through, by its full path.
const SUDO_PROGRAM: &str = "/usr/bin/sudo";

/// The folder launchd reads the system domain's property lists from.
pub(crate) const SYSTEM_LIST_FOLDER: &str = "/Library/LaunchDaemons";

// The agent's list is the person's, and launchd refuses one that others can write.
const AGENT_LIST_MODE: u32 = 0o644;

// One program path and the fixed XML envelope fit well below this bound.
const MAX_LIST_BYTES: u64 = 64 * 1024;

// How long an uninstall waits before its one retry of a removal launchd answers is still running.
const BUSY_RETRY_DELAY: Duration = Duration::from_secs(1);

/// How long launchd leaves the service to exit after asking it to stop before it kills it: the
/// stop's whole drain and the kill grace past it, in whole seconds.
pub(crate) const EXIT_TIME_OUT_SECONDS: u64 =
    (DAEMON_STOP_DRAIN_BOUND_MS + DAEMON_KILL_GRACE_MS).div_ceil(1_000);

/// What one `launchctl` run answered.
pub(crate) struct LaunchctlAnswer {
    /// How it exited.
    pub(crate) status: std::process::ExitStatus,
    /// What it printed.
    pub(crate) stdout: Vec<u8>,
    /// What it wrote on its error stream.
    pub(crate) stderr: Vec<u8>,
}

/// The service's login agent on this Mac, for the account this run acts for.
#[derive(Clone, Copy, Debug)]
pub struct ServiceRegistration {
    // The account's user id, 0 when a run with root's rights names no other account.
    user_id: u32,
    runs_as_root: bool,
}

/// The service's login agent for the account this run acts for: the user running this process,
/// or with root's rights the account `SUDO_UID` names; `None` only where the system gives the
/// process no user id, which macOS always gives.
pub fn service_registration() -> Option<ServiceRegistration> {
    let runs_as_root = geteuid().is_root();
    let user_id = if runs_as_root {
        std::env::var_os("SUDO_UID")
            .and_then(|value| value.to_str()?.parse::<u32>().ok())
            .unwrap_or(0)
    } else {
        current_user_id()?
    };
    Some(ServiceRegistration {
        user_id,
        runs_as_root,
    })
}

// The agent's property list, as launchd reads it.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct AgentList {
    label: String,
    program_arguments: Vec<PathBuf>,
    run_at_load: bool,
    exit_time_out: u64,
}

impl AgentList {
    // The list that starts `daemon_program` with no arguments at login, never restarted by launchd
    // after it exits, and given the stop's whole drain before launchd kills it.
    fn naming(daemon_program: &Path) -> Self {
        Self {
            label: DAEMON_LAUNCHD_LABEL.to_owned(),
            program_arguments: vec![daemon_program.to_owned()],
            run_at_load: true,
            exit_time_out: EXIT_TIME_OUT_SECONDS,
        }
    }
}

/// This takeover's exact command-line registration. Holding both handles
/// prevents a later file or folder from reusing the original identity.
#[derive(Debug)]
pub struct LoginAgentSelection {
    registration: ServiceRegistration,
    path: PathBuf,
    parent: HeldFolder,
    file: File,
    facts: FileFacts,
    program: PathBuf,
}

impl LoginAgentSelection {
    /// The program read from the selected command-line registration.
    pub fn program(&self) -> &Path {
        &self.program
    }

    /// Confirm the selected account, folder, file and original contents.
    /// Refuse any change, including a new list at the same path.
    pub fn verify(&self) -> Result<(), ServiceRegistrationError> {
        let current = self.registration.select_login_agent()?;
        if self.path != current.path
            || self.facts != current.facts
            || self.program.as_os_str() != current.program.as_os_str()
        {
            return Err(self.changed(io::ErrorKind::InvalidData.into()));
        }
        self.parent
            .require_named_entry(self.folder())
            .map_err(|source| self.changed(source))
    }

    /// Enable and load this exact registration. Recheck after enabling in case
    /// the list changed while launchd processed the request.
    pub fn bootstrap(&self) -> Result<(), ServiceRegistrationError> {
        let target = self.registration.service_target()?;
        let domain = self.registration.domain_target()?;
        self.verify()?;
        run_launchctl("enable", ["enable", &target])?.succeeded("enable")?;
        let arguments = [
            OsStr::new("bootstrap"),
            OsStr::new(&domain),
            self.path.as_os_str(),
        ];
        self.verify()?;
        run_launchctl("bootstrap", arguments)?.succeeded("bootstrap")
    }

    /// Remove only the selected, unloaded registration. Never stop another
    /// agent. Fail if the login session is unavailable or the selection changed.
    pub fn retire(self) -> Result<(), ServiceRegistrationError> {
        if self.registration.runs_as_root() || !self.registration.has_screen_session()? {
            return Err(self.changed(io::ErrorKind::PermissionDenied.into()));
        }
        self.remove(false)
    }

    /// Unload and remove the selected CLI list, including an unloaded
    /// installation in an account without an active login session.
    pub fn uninstall(self) -> Result<(), ServiceRegistrationError> {
        self.registration.boot_out_agent(Some(&self))?;
        self.remove(true)
    }

    fn remove(self, allow_logged_out: bool) -> Result<(), ServiceRegistrationError> {
        let name = Path::new(self.path.file_name().expect("the selected list has a name"));
        let remove = |source| ServiceRegistrationError::Remove {
            path: self.path.clone(),
            source,
        };
        let removed = self
            .parent
            .remove_regular_file_while(self.folder(), name, &self.file, || {
                // Require a missing label. Only an explicit uninstall can
                // remove the file when there is no login domain at all.
                if self
                    .registration
                    .agent_loaded(allow_logged_out)
                    .map_err(io::Error::other)?
                {
                    return Ok(false);
                }
                self.verify().map_err(io::Error::other)?;
                Ok(true)
            })
            .map_err(remove)?;
        if !removed {
            return Err(remove(io::ErrorKind::ResourceBusy.into()));
        }
        self.parent.flush(self.folder()).map_err(remove)
    }

    fn folder(&self) -> &Path {
        self.path.parent().expect("a login list has a folder")
    }

    fn changed(&self, source: io::Error) -> ServiceRegistrationError {
        ServiceRegistrationError::Read {
            path: self.path.clone(),
            source,
        }
    }
}

impl ServiceRegistration {
    /// Select the original command-line login list before a takeover.
    /// Fail for an absent, displaced, foreign or modified registration.
    pub fn select_login_agent(&self) -> Result<LoginAgentSelection, ServiceRegistrationError> {
        let home = self.account_home()?;
        let path = self.agent_list_path()?;
        let read = |source| ServiceRegistrationError::Read {
            path: path.clone(),
            source,
        };
        if !self.is_account_home()? {
            return Err(read(io::ErrorKind::PermissionDenied.into()));
        }
        let folder = path.parent().expect("a login list has a folder");
        let name = Path::new(path.file_name().expect("a login list has a name"));
        let parent = HeldFolder::open_stored(&home, folder).map_err(read)?;
        let (file, facts) = parent
            .open_isolated_file(folder, name)
            .map_err(read)?
            .ok_or_else(|| read(io::ErrorKind::NotFound.into()))?;
        let user = self.account_user_id()?;
        require_account_entry(&parent.folder, user).map_err(read)?;
        require_account_entry(&file, user).map_err(read)?;
        let mut contents = Vec::new();
        (&file)
            .take(MAX_LIST_BYTES + 1)
            .read_to_end(&mut contents)
            .map_err(read)?;
        if contents.len() as u64 > MAX_LIST_BYTES {
            return Err(read(io::ErrorKind::InvalidData.into()));
        }
        let list: AgentList = plist::from_bytes(&contents)
            .map_err(|error| read(io::Error::new(io::ErrorKind::InvalidData, error)))?;
        let program = list
            .program_arguments
            .into_iter()
            .next()
            .filter(|program| program.is_absolute())
            .ok_or_else(|| read(io::ErrorKind::InvalidData.into()))?;
        if launchd_list_text(&AgentList::naming(&program))
            .map_err(read)?
            .as_bytes()
            != contents
            || file_facts_of(&file).map_err(read)? != facts
        {
            return Err(read(io::ErrorKind::InvalidData.into()));
        }
        parent.require_named_entry(folder).map_err(read)?;
        crate::entry_identity::require_named_entry(&path, &file).map_err(read)?;
        Ok(LoginAgentSelection {
            registration: *self,
            path,
            parent,
            file,
            facts,
            program,
        })
    }

    /// Which registration starts the service at login: none when `$HOME` is not the account's
    /// home in the user database, since the agent's service runs with that home and listens under
    /// it, a check skipped under root's rights; else the command line's when its own list is in
    /// the account's `Library/LaunchAgents`, else the app's when launchd has the label loaded in
    /// the account's login session, else none. Fails when the user database, the list's folder or
    /// `launchctl` cannot be read.
    pub fn owner(&self) -> Result<ServiceOwner, ServiceRegistrationError> {
        if !self.is_account_home()? {
            return Ok(ServiceOwner::None);
        }
        let path = self.agent_list_path()?;
        match fs::symlink_metadata(&path) {
            Ok(_) => return Ok(ServiceOwner::CommandLine),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(source) => return Err(ServiceRegistrationError::Read { path, source }),
        }
        Ok(if self.is_agent_loaded()? {
            ServiceOwner::App
        } else {
            ServiceOwner::None
        })
    }

    /// Installs the command line's login agent starting `daemon_program`: the list written through
    /// a temporary file renamed into place, then `launchctl enable` and `bootstrap` into the
    /// login session, which starts the service. A list naming another program is booted out and
    /// rewritten first; with no one logged in at the screen only the list is written. Under root's
    /// rights the list, and a folder it makes, are handed to the account. The caller has read the
    /// owner first. Fails with the step that failed and its cause.
    pub fn install(
        &self,
        daemon_program: &Path,
        selected: Option<&LoginAgentSelection>,
    ) -> Result<ServiceInstall, ServiceRegistrationError> {
        let path = self.agent_list_path()?;
        if !self.is_account_home()?
            || selected.is_some_and(|prior| {
                prior.path != path || prior.registration.user_id != self.user_id
            })
        {
            return Err(ServiceRegistrationError::Read {
                path,
                source: io::ErrorKind::PermissionDenied.into(),
            });
        }
        let written;
        let agent = if let Some(agent) = selected
            && agent.program().as_os_str() == daemon_program.as_os_str()
        {
            agent.verify()?;
            if self.is_agent_loaded()? {
                agent.verify()?;
                return Ok(ServiceInstall::Unchanged);
            }
            agent
        } else {
            if let Some(prior) = selected {
                self.boot_out_agent(Some(prior))?;
            }
            written = self.write_agent_list(&path, daemon_program, selected)?;
            &written
        };
        if !self.has_screen_session()? {
            agent.verify()?;
            return Ok(ServiceInstall::AtNextLogin);
        }
        agent.bootstrap()?;
        Ok(ServiceInstall::Loaded)
    }

    /// The program the command line's own login agent starts, read from its list; `None` with no
    /// list. Fails when the list cannot be read.
    pub fn agent_program(&self) -> Result<Option<PathBuf>, ServiceRegistrationError> {
        let written: Option<AgentList> = read_launchd_list(&self.agent_list_path()?)?;
        Ok(written.and_then(|list| list.program_arguments.into_iter().next()))
    }

    /// Whether the person turned the command line's own login agent off in Login Items, which
    /// launchd does not honor when asked to start it, so a start reads it first. Blocks on the
    /// system's answer. Fails when the list's folder cannot be read, and with
    /// [`ServiceRegistrationError::UnknownLoginItemStatus`] on a status this build does not know.
    pub fn is_turned_off(&self) -> Result<bool, ServiceRegistrationError> {
        is_list_turned_off(self.agent_list_path()?)
    }

    /// Starts the registered service in the login session; a running one is left running. Fails
    /// with `launchctl kickstart`'s exit status when it refuses, as it does for an agent that is
    /// not loaded or is turned off.
    pub fn kickstart(&self) -> Result<(), ServiceRegistrationError> {
        run_launchctl("kickstart", ["kickstart", &self.service_target()?])?.succeeded("kickstart")
    }

    /// Whether a person is logged in at this Mac's screen, read from whether this user's login
    /// session exists in launchd. Fail on an inconclusive answer.
    pub fn has_screen_session(&self) -> Result<bool, ServiceRegistrationError> {
        let domain_target = self.domain_target()?;
        Ok(run_launchctl("print", ["print", &domain_target])?
            .printed(&[PRINT_NO_DOMAIN_STATUS])?
            .is_some())
    }

    /// Whether this run has root's rights, as under `sudo`, so the system service is installed and
    /// removed directly, with no administrator password prompt.
    pub fn runs_as_root(&self) -> bool {
        self.runs_as_root
    }

    /// The account's home folder, where its agent's list and the service's data folder live: from
    /// the user database under root's rights, since `sudo` may keep or replace `HOME`, else
    /// `$HOME`. Fails with [`ServiceRegistrationError::NoInvokingAccount`] under root's rights
    /// with no account named, and when the home cannot be read.
    pub fn account_home(&self) -> Result<PathBuf, ServiceRegistrationError> {
        if self.runs_as_root {
            return Ok(self.account()?.dir);
        }
        std::env::home_dir().ok_or(ServiceRegistrationError::NoHomeFolder)
    }

    /// Whether launchd has the label loaded in the account's login session, whichever list it
    /// came from. Fails when `launchctl` cannot start, and with
    /// [`ServiceRegistrationError::NoInvokingAccount`] under root's rights with no account named.
    pub fn is_agent_loaded(&self) -> Result<bool, ServiceRegistrationError> {
        self.agent_loaded(true)
    }

    // Discovery accepts a missing login session. Retirement needs the exact reply.
    fn agent_loaded(&self, allow_logged_out: bool) -> Result<bool, ServiceRegistrationError> {
        let service_target = self.service_target()?;
        let absent: &[i32] = if allow_logged_out {
            &[PRINT_NO_SERVICE_STATUS, PRINT_NO_DOMAIN_STATUS]
        } else {
            &[PRINT_NO_SERVICE_STATUS]
        };
        Ok(run_launchctl("print", ["print", &service_target])?
            .printed(absent)?
            .is_some())
    }

    /// Unload the selected login agent and wait for it to exit. With no selection,
    /// only the app's agent can be unloaded. Refuse a changed list on either attempt.
    pub fn boot_out_agent(
        &self,
        selected: Option<&LoginAgentSelection>,
    ) -> Result<(), ServiceRegistrationError> {
        let service_target = self.service_target()?;
        let arguments = ["bootout", "--wait", service_target.as_str()];
        let mut retried = false;
        if !self.has_screen_session()? {
            if let Some(agent) = selected {
                agent.verify()?;
            }
            return Ok(());
        }
        loop {
            if let Some(agent) = selected {
                if agent.registration.user_id != self.user_id {
                    return Err(agent.changed(io::ErrorKind::PermissionDenied.into()));
                }
                agent.verify()?;
            } else {
                match self.owner()? {
                    ServiceOwner::App => {}
                    ServiceOwner::None => return Ok(()),
                    ServiceOwner::CommandLine => {
                        return Err(ServiceRegistrationError::Read {
                            path: self.agent_list_path()?,
                            source: io::ErrorKind::ResourceBusy.into(),
                        });
                    }
                }
            }
            let answer = run_launchctl("bootout", arguments)?;
            match answer.status.code() {
                Some(libc::ESRCH) => return Ok(()),
                Some(libc::EINPROGRESS) if !retried => {
                    retried = true;
                    thread::sleep(BUSY_RETRY_DELAY);
                }
                _ => return answer.succeeded("bootout"),
            }
        }
    }

    /// The command that runs `program` as the account: under root's rights through
    /// `/usr/bin/sudo -H -u #<user id> --`, which sets the account's home, its groups and a clean
    /// environment, so what the program writes in the home is the account's; otherwise `program`
    /// itself. Fails with [`ServiceRegistrationError::NoInvokingAccount`] under root's rights with
    /// no account named.
    pub fn account_command(&self, program: &Path) -> Result<Command, ServiceRegistrationError> {
        if !self.runs_as_root {
            return Ok(Command::new(program));
        }
        let mut command = Command::new(SUDO_PROGRAM);
        command
            .args(["-H", "-u"])
            .arg(format!("#{}", self.account_user_id()?))
            .arg("--")
            .arg(program);
        Ok(command)
    }

    /// The account's entry in the user database. Fails with
    /// [`ServiceRegistrationError::NoInvokingAccount`] under root's rights with no account named
    /// or one with no entry, and with [`ServiceRegistrationError::Account`] when the database
    /// cannot be read or has no entry for this run's own account.
    pub(crate) fn account(self) -> Result<User, ServiceRegistrationError> {
        User::from_uid(Uid::from_raw(self.account_user_id()?))
            .map_err(|errno| ServiceRegistrationError::Account {
                source: io::Error::from(errno),
            })?
            .ok_or_else(|| {
                if self.runs_as_root {
                    return ServiceRegistrationError::NoInvokingAccount;
                }
                ServiceRegistrationError::Account {
                    source: io::Error::new(
                        io::ErrorKind::NotFound,
                        "the account has no entry in the user database",
                    ),
                }
            })
    }

    // The account's user id; root's own is never one, so a run with root's rights that names no
    // other account refuses every step that acts for the account.
    fn account_user_id(self) -> Result<u32, ServiceRegistrationError> {
        if self.user_id == 0 {
            return Err(ServiceRegistrationError::NoInvokingAccount);
        }
        Ok(self.user_id)
    }

    /// Whether `$HOME` is this account's home in the user database, so a run under a private home
    /// never reads, starts, writes or removes the account's own agent, whose service could never
    /// answer it there. Under root's rights the home is the account's own by construction. Fails
    /// when `$HOME` or the user database cannot be read.
    pub fn is_account_home(&self) -> Result<bool, ServiceRegistrationError> {
        if self.runs_as_root {
            return Ok(true);
        }
        let home = std::env::home_dir().ok_or(ServiceRegistrationError::NoHomeFolder)?;
        Ok(home == self.account()?.dir)
    }

    // The command line's own list: `<home>/Library/LaunchAgents/<label>.plist`.
    fn agent_list_path(self) -> Result<PathBuf, ServiceRegistrationError> {
        Ok(self
            .account_home()?
            .join("Library/LaunchAgents")
            .join(format!("{DAEMON_LAUNCHD_LABEL}.plist")))
    }

    // Retain the original directory on replacement and require a vacant name
    // for a new agent. Change ownership only on verified open handles.
    fn write_agent_list(
        self,
        path: &Path,
        program: &Path,
        selected: Option<&LoginAgentSelection>,
    ) -> Result<LoginAgentSelection, ServiceRegistrationError> {
        let failure = |source: io::Error| ServiceRegistrationError::Write {
            path: path.to_owned(),
            source,
        };
        let contents = launchd_list_text(&AgentList::naming(program)).map_err(failure)?;
        if !program.is_absolute() || contents.len() as u64 > MAX_LIST_BYTES {
            return Err(failure(io::ErrorKind::InvalidInput.into()));
        }
        let folder = path.parent().expect("the agent's list has a parent");
        let account = self.account()?;
        let assign = |handle: &File| -> Result<(), ServiceRegistrationError> {
            if self.runs_as_root {
                fchown(handle, Some(account.uid), Some(account.gid))
                    .map_err(|error| failure(error.into()))?;
            }
            Ok(())
        };
        let created;
        let (parent, change) = if let Some(prior) = selected {
            (&prior.parent, ConditionalWrite::Replace(&prior.file))
        } else {
            let home = self.account_home()?;
            let mut current = HeldFolder::open_stored(&home, &home).map_err(failure)?;
            let mut parent = home.clone();
            for part in ["Library", "LaunchAgents"] {
                let next = parent.join(part);
                current = match HeldFolder::open_stored(&home, &next) {
                    Ok(existing) => existing,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        require_account_entry(&current.folder, account.uid.as_raw())
                            .map_err(failure)?;
                        let child = current
                            .create_held_copy_child(&parent, OsStr::new(part))
                            .map_err(failure)?;
                        assign(&child.folder)?;
                        child
                    }
                    Err(error) => return Err(failure(error)),
                };
                parent = next;
            }
            created = current;
            (&created, ConditionalWrite::Create(AGENT_LIST_MODE))
        };
        require_account_entry(&parent.folder, account.uid.as_raw()).map_err(failure)?;
        let identity = write_file_atomically_while(
            path,
            contents.as_bytes(),
            parent,
            change,
            || {
                if let Some(prior) = selected {
                    prior.verify().map_err(io::Error::other)?;
                } else {
                    require_account_entry(&parent.folder, account.uid.as_raw())?;
                }
                Ok(true)
            },
            |_| true,
        )
        .map_err(|error| failure(io::Error::other(error)))?
        .ok_or_else(|| failure(io::ErrorKind::ResourceBusy.into()))?;
        if self.runs_as_root {
            let name = Path::new(path.file_name().expect("the login list has a name"));
            let (file, _) = parent
                .open_isolated_file(folder, name)
                .map_err(failure)?
                .filter(|(_, facts)| facts.identity == identity)
                .ok_or_else(|| failure(io::ErrorKind::InvalidData.into()))?;
            assign(&file)?;
        }
        parent.flush(folder).map_err(failure)?;
        let written = self.select_login_agent()?;
        parent.require_named_entry(folder).map_err(failure)?;
        if written.facts.identity != identity || written.program.as_os_str() != program.as_os_str()
        {
            return Err(failure(io::ErrorKind::InvalidData.into()));
        }
        Ok(written)
    }

    // The account's login session in launchd.
    fn domain_target(self) -> Result<String, ServiceRegistrationError> {
        Ok(format!("gui/{}", self.account_user_id()?))
    }

    // The service's label in the account's login session.
    fn service_target(self) -> Result<String, ServiceRegistrationError> {
        Ok(format!(
            "gui/{}/{DAEMON_LAUNCHD_LABEL}",
            self.account_user_id()?
        ))
    }
}

fn require_account_entry(handle: &File, user: u32) -> io::Result<()> {
    let metadata = handle.metadata()?;
    if metadata.uid() != user
        || metadata.mode() & 0o022 != 0
        || grants_others(handle, user, FolderRights::Any)?
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

/// Whether the person turned the legacy launchd list at `path` off in Login Items. Blocks on the
/// system's answer. Fails when the list's folder cannot be read, and with
/// [`ServiceRegistrationError::UnknownLoginItemStatus`] on a status this build does not know.
pub(crate) fn is_list_turned_off(path: PathBuf) -> Result<bool, ServiceRegistrationError> {
    match read_login_item_status(&path) {
        Ok(status) => Ok(status == LoginItemStatus::TurnedOff),
        Err(LoginItemStatusError::File(source)) => {
            Err(ServiceRegistrationError::Read { path, source })
        }
        Err(LoginItemStatusError::UnknownStatus { value }) => {
            Err(ServiceRegistrationError::UnknownLoginItemStatus { value })
        }
    }
}

impl LaunchctlAnswer {
    /// Only a documented absence for this target permits treating it as missing.
    /// Propagate launch failures, signals and permission errors.
    pub(crate) fn printed(
        self,
        absent: &[i32],
    ) -> Result<Option<Vec<u8>>, ServiceRegistrationError> {
        if self
            .status
            .code()
            .is_some_and(|code| absent.contains(&code))
        {
            return Ok(None);
        }
        self.succeeded("print")?;
        Ok(Some(self.stdout))
    }

    /// Ok when `launchctl` exited 0, else its refusal of `step` with its status and error text.
    pub(crate) fn succeeded(&self, step: &'static str) -> Result<(), ServiceRegistrationError> {
        if self.status.success() {
            return Ok(());
        }
        Err(ServiceRegistrationError::Refused {
            step,
            status: self.status,
            message: String::from_utf8_lossy(&self.stderr).trim().to_owned(),
        })
    }
}

/// Runs `launchctl` with `arguments` for `step` and waits for it, its output and its error stream
/// kept. Fails when it cannot be started.
pub(crate) fn run_launchctl(
    step: &'static str,
    arguments: impl IntoIterator<Item = impl AsRef<OsStr>>,
) -> Result<LaunchctlAnswer, ServiceRegistrationError> {
    let mut command = Command::new(LAUNCHCTL_PROGRAM);
    command
        .args(arguments)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let Output {
        status,
        stdout,
        stderr,
    } = crate::macos::secret_pipe::spawn_tool(command, None)
        .and_then(std::process::Child::wait_with_output)
        .map_err(|source| ServiceRegistrationError::Start { step, source })?;
    Ok(LaunchctlAnswer {
        status,
        stdout,
        stderr,
    })
}

/// The launchd property list at `path`, or `None` when no file is there. Fails when the file
/// cannot be read or is not such a list.
pub(crate) fn read_launchd_list<T: DeserializeOwned>(
    path: &Path,
) -> Result<Option<T>, ServiceRegistrationError> {
    let read_failure = |source: io::Error| ServiceRegistrationError::Read {
        path: path.to_owned(),
        source,
    };
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(missing) if missing.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => return Err(read_failure(source)),
    };
    plist::from_bytes(&bytes)
        .map(Some)
        .map_err(|source| read_failure(io::Error::new(io::ErrorKind::InvalidData, source)))
}

/// `list` as the text of the XML property list launchd reads, which a root step writes from its
/// arguments. Fails when a value has no property-list form.
pub(crate) fn launchd_list_text(list: &impl Serialize) -> io::Result<String> {
    let mut contents = Vec::new();
    plist::to_writer_xml(&mut contents, list)
        .map_err(|source| io::Error::new(io::ErrorKind::InvalidInput, source))?;
    Ok(String::from_utf8(contents).expect("the XML property list writer writes UTF-8"))
}

/// The exit status `launchctl bootout` answers for a service that is not loaded, as a root step
/// takes it.
pub(crate) fn not_loaded_status() -> OsString {
    OsString::from(libc::ESRCH.to_string())
}
