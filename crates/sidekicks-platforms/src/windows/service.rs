//! Task Scheduler owns both launches. Only its console tool sees a password.

use std::ffi::OsString;
use std::fs;
use std::io::{self, Write as _};
use std::os::windows::ffi::OsStringExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use ::windows::Win32::Foundation::{
    E_NOINTERFACE, ERROR_FILE_NOT_FOUND, ERROR_LOGON_FAILURE, ERROR_PASSWORD_EXPIRED,
    ERROR_PASSWORD_MUST_CHANGE, ERROR_PATH_NOT_FOUND, ERROR_WRONG_PASSWORD, RPC_E_CHANGED_MODE,
    SCHED_E_ALREADY_RUNNING, SCHED_E_USER_NOT_LOGGED_ON, VARIANT_FALSE, VARIANT_TRUE,
};
use ::windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use ::windows::Win32::System::TaskScheduler::{
    IExecAction, IExecAction2, ILogonTrigger, IRegisteredTask, ITaskDefinition, ITaskFolder,
    ITaskService, TASK_ACTION_EXEC, TASK_CREATE, TASK_CREATE_OR_UPDATE, TASK_INSTANCES_IGNORE_NEW,
    TASK_LOGON_INTERACTIVE_TOKEN, TASK_LOGON_PASSWORD, TASK_RUNLEVEL_LUA, TASK_STATE_RUNNING,
    TASK_TRIGGER_BOOT, TASK_TRIGGER_LOGON, TaskScheduler,
};
use ::windows::Win32::System::Variant::VARIANT;
use ::windows::core::{BSTR, HRESULT, Interface as _};
use sidekicks_contracts::app_identity::{APP_BUNDLE_IDENTIFIER, APP_DISPLAY_NAME};
use windows_sys::Win32::UI::Shell::IsUserAnAdmin;

use crate::service::{BANNERS_MODE, ScheduledService, ScheduledStartup, WhileSignedOut};
use crate::windows::address_opening::can_reach_display;
use crate::windows::known_folder::{native_account_home, system_folder};
use crate::windows::process_user::{account_sid_text, read_user_sid_text};
use crate::windows::volume::is_local_drive_path;
use crate::{
    ServiceOwner, check_private_run_folder, create_private_run_folder, daemon_run_folder, real_path,
};

mod hold;

pub(crate) use hold::{take_mutex, update_wsl_status};

const LOGIN: &str = "Background service";
const SIGNED_OUT: &str = "Background service (signed out)";

// Keep retrying a failed start. The scheduler leaves a normal exit alone.
const RESTART_COUNT: i32 = 999;

/// The account's scheduled service. Each operation stays on one thread in its COM apartment.
#[derive(Debug)]
pub(crate) struct Scheduler;

struct Account {
    scheduler: ITaskService,
    folder: Option<ITaskFolder>,
    user: String,
    sid: String,
}

struct Registration {
    task: IRegisteredTask,
    owner: ServiceOwner,
    program: PathBuf,
}

struct Tasks {
    login: Option<Registration>,
    signed_out: Option<Registration>,
}

impl ScheduledService for Scheduler {
    fn read(&self) -> io::Result<ScheduledStartup> {
        with_account(|account| {
            let tasks = account.tasks()?;
            let registration = tasks.login.as_ref().or(tasks.signed_out.as_ref());
            Ok(ScheduledStartup {
                process: crate::service::ScheduledProcess::LoginTask,
                owner: registration.map_or(ServiceOwner::None, |entry| entry.owner),
                is_login_enabled: tasks
                    .login
                    .as_ref()
                    .map(Registration::is_enabled)
                    .transpose()?
                    .unwrap_or(false),
                program: registration.map(|entry| entry.program.clone()),
                while_signed_out: tasks.while_signed_out()?,
            })
        })
    }

    fn install(&self, program: &Path, owner: ServiceOwner, signed_out: bool) -> io::Result<()> {
        let program = real_path(program)?;
        if !is_local_drive_path(&program) || !program.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the service must be installed from a local program",
            ));
        }
        with_account(|account| {
            let existing = account.tasks()?;
            let folder = account.ensure_folder()?;
            let login = account.definition(
                &program,
                owner,
                false,
                signed_out || existing.signed_out.is_some(),
            )?;
            if signed_out {
                account.register_signed_out(&program, owner)?;
            }
            let installed = register_login(&folder, &login, &account.sid, existing.login.is_some());
            if let Err(failure) = installed {
                if signed_out && existing.signed_out.is_none() {
                    account.remove(SIGNED_OUT).map_err(|rollback| {
                        io::Error::other(format!(
                            "{failure}. The signed-out task could not be removed: {rollback}"
                        ))
                    })?;
                }
                return Err(failure);
            }
            Ok(())
        })
    }

    fn start(&self, password_refreshed: bool) -> io::Result<()> {
        with_account(|account| {
            let tasks = account.tasks()?;
            // On access denied let the daemon attempt the hold itself, so it records the
            // collision in the private status file before exiting.
            match hold::is_running() {
                Ok(true) => return Ok(()),
                Err(error) if error.kind() != io::ErrorKind::PermissionDenied => return Err(error),
                Ok(false) | Err(_) => {}
            }
            if let Some(task) = &tasks.signed_out
                && task.is_enabled()?
                && (password_refreshed || !task.password_failed()?)
            {
                // A password may have changed since the scheduler last ran this task. The login
                // instance reads the new result and runs the service itself in that case.
                // SAFETY: the task belongs to this account. Its action takes no parameters.
                if let Err(failure) = unsafe { task.task.Run(&VARIANT::default()) }
                    && failure.code() != SCHED_E_ALREADY_RUNNING
                    && !password_failed(failure.code().0)
                {
                    return Err(failure.into());
                }
            }
            if let Some(login) = tasks.login {
                run_login_task(&login)?;
            } else if tasks.signed_out.is_none() {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "no service task is installed",
                ));
            }
            Ok(())
        })
    }

    fn uninstall(&self) -> io::Result<()> {
        with_account(|account| {
            let tasks = account.tasks()?;
            if hold::is_running()? {
                return Err(io::Error::other("the background service is still running"));
            }
            if tasks.signed_out.is_some() {
                account.remove(SIGNED_OUT)?;
            }
            if tasks.login.is_some() {
                account.remove(LOGIN)?;
            }
            let folder = daemon_run_folder()?;
            if folder.folder_path.try_exists()? {
                check_private_run_folder(&folder.folder_path).map_err(io::Error::other)?;
                let program_file = folder.bridge_program()?.map(|(path, _)| path);
                for path in [folder.token_path, folder.status_path]
                    .into_iter()
                    .chain(program_file)
                {
                    if let Err(error) = fs::remove_file(path)
                        && error.kind() != io::ErrorKind::NotFound
                    {
                        return Err(error);
                    }
                }
            }
            Ok(())
        })
    }
}

/// Starts the interactive listener after a service restart while someone is still signed in.
pub(crate) fn service_started() -> io::Result<()> {
    if can_reach_display(&[]) {
        return Ok(());
    }
    with_account(|account| {
        let tasks = account.tasks()?;
        let signed_out = tasks.while_signed_out()?;
        if matches!(
            signed_out,
            WhileSignedOut::On | WhileSignedOut::WslSessionsWait
        ) && let Some(login) = tasks.login
        {
            run_login_task(&login)?;
        }
        Ok(())
    })
}

fn run_login_task(login: &Registration) -> io::Result<()> {
    // SAFETY: this process's account owns the checked task. Its action takes no parameters.
    match unsafe { login.task.Run(&VARIANT::default()) } {
        Ok(_) => Ok(()),
        Err(error)
            if matches!(
                error.code(),
                SCHED_E_ALREADY_RUNNING | SCHED_E_USER_NOT_LOGGED_ON
            ) =>
        {
            Ok(())
        }
        Err(error) => Err(error.into()),
    }
}

fn with_account<T>(operation: impl FnOnce(&Account) -> io::Result<T>) -> io::Result<T> {
    let home = std::env::home_dir().ok_or_else(|| io::Error::other("no home folder"))?;
    if real_path(&home)? != real_path(&native_account_home()?)?
        || daemon_run_folder()?.folder_path
            != crate::windows::run_folder::account_run_paths(&home)?[0]
    {
        return Err(io::Error::other(
            "the service requires this account's own home and run folder",
        ));
    }
    // SAFETY: the reserved parameter is null. A thread already in another apartment uses it.
    let joined = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    if joined != RPC_E_CHANGED_MODE {
        joined.ok()?;
    }
    let result = Account::connect().and_then(|account| operation(&account));
    if joined.is_ok() {
        // SAFETY: all interfaces have dropped and this balances one successful initialization.
        unsafe { CoUninitialize() };
    }
    result
}

impl Account {
    fn connect() -> io::Result<Self> {
        let empty = VARIANT::default();
        // SAFETY: the thread joined COM, the server is local, and empty credentials select
        // this process's account. All strings and interfaces live through their calls.
        unsafe {
            let scheduler: ITaskService =
                CoCreateInstance(&TaskScheduler, None, CLSCTX_INPROC_SERVER)?;
            scheduler.Connect(&empty, &empty, &empty, &empty)?;
            let user = scheduler.ConnectedUser()?.to_string();
            let domain = scheduler.ConnectedDomain()?.to_string();
            let user = if domain.is_empty() || user.contains('\\') {
                user
            } else {
                format!("{domain}\\{user}")
            };
            let folder = optional(scheduler.GetFolder(&format!("\\{APP_DISPLAY_NAME}").into()))?;
            Ok(Self {
                scheduler,
                folder,
                user,
                sid: read_user_sid_text()?,
            })
        }
    }

    fn ensure_folder(&self) -> io::Result<ITaskFolder> {
        if let Some(folder) = &self.folder {
            return Ok(folder.clone());
        }
        // SAFETY: a live local scheduler. The new folder inherits the scheduler's permissions.
        unsafe {
            Ok(self
                .scheduler
                .GetFolder(&"\\".into())?
                .CreateFolder(&APP_DISPLAY_NAME.into(), &VARIANT::default())?)
        }
    }

    fn tasks(&self) -> io::Result<Tasks> {
        Ok(Tasks {
            login: self.read_task(LOGIN)?,
            signed_out: self.read_task(SIGNED_OUT)?,
        })
    }

    fn read_task(&self, name: &str) -> io::Result<Option<Registration>> {
        let Some(folder) = &self.folder else {
            return Ok(None);
        };
        // SAFETY: these are local interfaces and every output is a live slot of its native type.
        unsafe {
            let Some(task) = optional(folder.GetTask(&name.into()))? else {
                return Ok(None);
            };
            let definition = task.Definition()?;
            let principal = definition.Principal()?;
            let mut user = BSTR::new();
            let mut source = BSTR::new();
            let mut level = TASK_RUNLEVEL_LUA;
            let mut logon = TASK_LOGON_INTERACTIVE_TOKEN;
            principal.UserId(&raw mut user)?;
            principal.RunLevel(&raw mut level)?;
            principal.LogonType(&raw mut logon)?;
            definition.RegistrationInfo()?.Source(&raw mut source)?;
            let expected_logon = if name == LOGIN {
                TASK_LOGON_INTERACTIVE_TOKEN
            } else {
                TASK_LOGON_PASSWORD
            };
            let owner = if source == registration_source(ServiceOwner::App) {
                ServiceOwner::App
            } else if source == registration_source(ServiceOwner::CommandLine) {
                ServiceOwner::CommandLine
            } else {
                ServiceOwner::None
            };
            let actions = definition.Actions()?;
            let mut count = 0;
            actions.Count(&raw mut count)?;
            // Task Scheduler can return a different account alias from ConnectedUser even
            // when registration used the token SID. Verify the identity behind that name.
            if owner == ServiceOwner::None
                || level != TASK_RUNLEVEL_LUA
                || logon != expected_logon
                || count != 1
                || (user != self.sid && account_sid_text(&OsString::from_wide(&user))? != self.sid)
            {
                return Err(foreign_task(name));
            }
            let action: IExecAction = actions.get_Item(1)?.cast()?;
            let mut path = BSTR::new();
            let mut arguments = BSTR::new();
            action.Path(&raw mut path)?;
            action.Arguments(&raw mut arguments)?;
            let program = PathBuf::from(OsString::from_wide(&path));
            if !is_local_drive_path(&program)
                || (!arguments.is_empty() && (name != LOGIN || arguments != BANNERS_MODE))
            {
                return Err(foreign_task(name));
            }
            Ok(Some(Registration {
                task,
                owner,
                program,
            }))
        }
    }

    fn definition(
        &self,
        program: &Path,
        owner: ServiceOwner,
        signed_out: bool,
        banners: bool,
    ) -> io::Result<ITaskDefinition> {
        let path = program
            .to_str()
            .ok_or_else(|| io::Error::other("the service path is not text"))?;
        if path.contains('%') {
            return Err(io::Error::other(
                "Task Scheduler expands percent signs in a program path",
            ));
        }
        let user = BSTR::from(self.sid.as_str());
        // SAFETY: the definition and all its children live on the calling thread's COM apartment.
        // The principal and trigger name this process's user. No call takes a password.
        unsafe {
            let task = self.scheduler.NewTask(0)?;
            task.RegistrationInfo()?
                .SetSource(&registration_source(owner).into())?;
            let principal = task.Principal()?;
            principal.SetUserId(&user)?;
            principal.SetRunLevel(TASK_RUNLEVEL_LUA)?;
            principal.SetLogonType(if signed_out {
                TASK_LOGON_PASSWORD
            } else {
                TASK_LOGON_INTERACTIVE_TOKEN
            })?;
            let triggers = task.Triggers()?;
            let login: ILogonTrigger = triggers.Create(TASK_TRIGGER_LOGON)?.cast()?;
            login.SetUserId(&user)?;
            if signed_out && IsUserAnAdmin() != 0 {
                triggers.Create(TASK_TRIGGER_BOOT)?;
            }
            let settings = task.Settings()?;
            settings.SetExecutionTimeLimit(&"PT0S".into())?;
            settings.SetStopIfGoingOnBatteries(VARIANT_FALSE)?;
            settings.SetDisallowStartIfOnBatteries(VARIANT_FALSE)?;
            settings.SetMultipleInstances(TASK_INSTANCES_IGNORE_NEW)?;
            settings.SetRestartInterval(&"PT1M".into())?;
            settings.SetRestartCount(RESTART_COUNT)?;
            let action: IExecAction = task.Actions()?.Create(TASK_ACTION_EXEC)?.cast()?;
            action.SetPath(&path.into())?;
            // Older schedulers expose only the original execution action.
            match action.cast::<IExecAction2>() {
                Ok(window) => window.SetHideAppWindow(VARIANT_TRUE)?,
                Err(error) if error.code() != E_NOINTERFACE => return Err(error.into()),
                Err(_) => {}
            }
            if banners {
                action.SetArguments(&BANNERS_MODE.into())?;
            }
            Ok(task)
        }
    }

    fn register_signed_out(&self, program: &Path, owner: ServiceOwner) -> io::Result<()> {
        let definition = self.definition(program, owner, true, false)?;
        let mut xml = BSTR::new();
        // SAFETY: the local definition writes one owned string into the live output.
        unsafe { definition.XmlText(&raw mut xml) }?;
        let run = daemon_run_folder()?;
        create_private_run_folder(&run.folder_path)?;
        check_private_run_folder(&run.folder_path).map_err(io::Error::other)?;
        // Task Scheduler serializes its definition as UTF-16. Only its own console reads a
        // password, directly from the terminal, with no intermediary pipe or shell.
        let mut file = tempfile::NamedTempFile::new_in(run.folder_path)?;
        let bytes: Vec<_> = std::iter::once(0xfeff_u16)
            .chain(xml.iter().copied())
            .flat_map(u16::to_le_bytes)
            .collect();
        file.write_all(&bytes)?;
        file.flush()?;
        let status = Command::new(system_folder().join("schtasks.exe"))
            .args([
                "/create",
                "/tn",
                &format!(r"\{APP_DISPLAY_NAME}\{SIGNED_OUT}"),
                "/xml",
            ])
            .arg(file.path())
            .args(["/ru", &self.user, "/f", "/hresult"])
            .status()?;
        if !status.success() {
            return Err(io::Error::other(format!(
                "Task Scheduler could not register the signed-out service ({status})"
            )));
        }
        Ok(())
    }

    fn remove(&self, name: &str) -> io::Result<()> {
        // SAFETY: the task was checked against this account and the application's source.
        unsafe { self.ensure_folder()?.DeleteTask(&name.into(), 0) }?;
        Ok(())
    }
}

impl Registration {
    fn is_enabled(&self) -> io::Result<bool> {
        // SAFETY: this task belongs to the current account and the COM apartment is alive.
        Ok(unsafe { self.task.Enabled()? } != VARIANT_FALSE)
    }

    fn password_failed(&self) -> io::Result<bool> {
        // SAFETY: this task belongs to the current account and the COM apartment is alive.
        unsafe {
            Ok(self.task.State()? != TASK_STATE_RUNNING
                && password_failed(self.task.LastTaskResult()?))
        }
    }
}

impl Tasks {
    fn while_signed_out(&self) -> io::Result<WhileSignedOut> {
        let Some(entry) = &self.signed_out else {
            return Ok(WhileSignedOut::Off);
        };
        if !entry.is_enabled()? {
            return Ok(WhileSignedOut::Off);
        }
        if entry.password_failed()? {
            return Ok(WhileSignedOut::PasswordOutOfDate);
        }
        if hold::wsl_sessions_wait()? {
            return Ok(WhileSignedOut::WslSessionsWait);
        }
        Ok(WhileSignedOut::On)
    }
}

fn register_login(
    folder: &ITaskFolder,
    task: &ITaskDefinition,
    user: &str,
    replaces: bool,
) -> io::Result<()> {
    let flags = if replaces {
        TASK_CREATE_OR_UPDATE
    } else {
        TASK_CREATE
    };
    // SAFETY: the scheduler receives a live definition and this account's interactive token.
    unsafe {
        folder.RegisterTaskDefinition(
            &LOGIN.into(),
            task,
            flags.0,
            &VARIANT::from(user),
            &VARIANT::default(),
            TASK_LOGON_INTERACTIVE_TOKEN,
            &VARIANT::default(),
        )?;
    }
    Ok(())
}

fn registration_source(owner: ServiceOwner) -> String {
    let suffix = match owner {
        ServiceOwner::App => "app",
        ServiceOwner::CommandLine => "cli",
        ServiceOwner::None => unreachable!("a registration always has an owner"),
    };
    format!("{APP_BUNDLE_IDENTIFIER}.{suffix}")
}

fn foreign_task(name: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("the task {name} is not this account's background service"),
    )
}

fn password_failed(result: i32) -> bool {
    [
        ERROR_LOGON_FAILURE,
        ERROR_PASSWORD_EXPIRED,
        ERROR_PASSWORD_MUST_CHANGE,
        ERROR_WRONG_PASSWORD,
    ]
    .into_iter()
    .any(|error| result == error.0.cast_signed() || result == HRESULT::from_win32(error.0).0)
}

fn optional<T>(result: ::windows::core::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error)
            if [ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND]
                .into_iter()
                .any(|missing| error.code() == HRESULT::from_win32(missing.0)) =>
        {
            Ok(None)
        }
        Err(error) => Err(error.into()),
    }
}
