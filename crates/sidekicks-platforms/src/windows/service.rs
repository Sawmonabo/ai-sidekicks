//! Task Scheduler owns both launches. Only its console tool sees a password.

use std::fs::File;
use std::io::{self, Read as _};
use std::os::windows::fs::OpenOptionsExt as _;
use std::path::Path;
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
    IExecAction, IExecAction2, ILogonTrigger, ITaskDefinition, ITaskFolder, ITaskService,
    TASK_ACTION_EXEC, TASK_CREATE, TASK_INSTANCES_IGNORE_NEW, TASK_LOGON_INTERACTIVE_TOKEN,
    TASK_LOGON_PASSWORD, TASK_RUNLEVEL_LUA, TASK_TRIGGER_BOOT, TASK_TRIGGER_LOGON, TASK_UPDATE,
    TaskScheduler,
};
use ::windows::Win32::System::Variant::VARIANT;
use ::windows::core::{BSTR, HRESULT, Interface as _};
use sidekicks_contracts::app_identity::{APP_BUNDLE_IDENTIFIER, APP_DISPLAY_NAME};
use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ};

use self::registration::{Action, REPAIR_PAIR, Registration, Triggers};
use crate::regular_write::staging_name;
use crate::service::{
    BANNERS_MODE, REGISTRATION_CHANGED, SERVICE_DISABLED, ScheduledService, ScheduledStartup,
    SelectedService, WhileSignedOut,
};
use crate::windows::address_opening::can_reach_display;
use crate::windows::file_system::{hold_parents, stage_task_file};
use crate::windows::folder_security::FolderSecurity;
use crate::windows::known_folder::{native_account_home, system_folder};
use crate::windows::process_user::read_user_sid_text;
use crate::windows::volume::is_local_drive_path;
use crate::{
    RunFile, RunningProgramPath, ServiceOwner, create_private_run_folder, daemon_run_folder,
    file_facts_of, read_running_program_path, real_path,
};

mod hold;
mod registration;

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

impl ScheduledService for Scheduler {
    fn read(&self) -> io::Result<ScheduledStartup> {
        with_account(|account| account.tasks()?.startup())
    }

    fn install(&self, selected: &SelectedService, signed_out: bool) -> io::Result<()> {
        let owner = selected.owner;
        let _writer = hold::change_registration()?;
        let program = selected.checked_program()?.to_owned();
        if owner == ServiceOwner::None || !is_local_drive_path(&program) || !program.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the service must be installed from a local program",
            ));
        }
        with_account(|account| {
            let folder = account.ensure_folder()?;
            let existing = account.tasks()?;
            let original_login = existing.login.as_ref().map(|entry| &entry.action);
            let original_signed = existing.signed_out.as_ref().map(|entry| &entry.action);
            if original_login.or(original_signed).is_some_and(|task| {
                task.owner != owner
                    || (signed_out && owner == ServiceOwner::App && task.program != program)
            }) {
                return Err(io::Error::other(REGISTRATION_CHANGED));
            }
            if original_login.is_some_and(|task| !task.starts_at_login()) {
                return Err(io::Error::other(SERVICE_DISABLED));
            }
            if !signed_out && original_signed.is_some_and(|task| task.program != program) {
                return Err(io::Error::other(REPAIR_PAIR));
            }
            let banners = signed_out || original_signed.is_some();
            let login_action = Action {
                owner,
                program: program.clone(),
                banners,
                enabled: true,
                triggers: Triggers::for_install(false),
            };
            let login = account.definition(&login_action, false)?;
            let signed_action = Action {
                owner,
                program,
                banners: false,
                enabled: true,
                triggers: Triggers::for_install(signed_out),
            };
            let expected_signed = if signed_out {
                Some(&signed_action)
            } else {
                original_signed
            };
            let result = (|| {
                if signed_out {
                    account.register_signed_out(selected, &signed_action)?;
                }
                // Windows can leave the password prompt open while the person edits a task.
                if !account.tasks()?.matches(original_login, expected_signed) {
                    return Err(io::Error::other(REGISTRATION_CHANGED));
                }
                selected.checked_program()?;
                register_login(&folder, &login, &account.sid, existing.login.is_some())?;
                let installed = account.tasks()?;
                if !installed.matches(Some(&login_action), expected_signed) {
                    return Err(io::Error::other(REGISTRATION_CHANGED));
                }
                installed.startup()?.require_startable()
            })();
            // schtasks gives us no identity for the task it wrote. Even an identical action
            // can now be a replacement, so never delete it to roll back a failed pair.
            result.map_err(|failure| {
                if !signed_out
                    || (original_signed.is_none()
                        && account
                            .tasks()
                            .is_ok_and(|tasks| tasks.signed_out.is_none()))
                {
                    return failure;
                }
                io::Error::new(
                    failure.kind(),
                    format!(
                        "{failure}. The signed-out task may have changed. Check both tasks in Task \
                         Scheduler, then run sidekicks daemon install --while-signed-out again."
                    ),
                )
            })
        })
    }

    fn start(&self, selected: &SelectedService, password_refreshed: bool) -> io::Result<()> {
        let _writer = hold::change_registration()?;
        with_account(|account| {
            let tasks = account.tasks()?;
            let startup = tasks.startup()?;
            selected.check(&startup)?;
            // On access denied let the daemon attempt the hold itself, so it records the
            // collision in the private status file before exiting.
            match hold::is_running() {
                Ok(true) => return Ok(()),
                Err(error) if error.kind() != io::ErrorKind::PermissionDenied => return Err(error),
                Ok(false) | Err(_) => {}
            }
            if let Some(task) = &tasks.signed_out
                && task.action.can_start()
                && (password_refreshed
                    || startup.while_signed_out != WhileSignedOut::PasswordOutOfDate)
            {
                // A password may have changed since the scheduler last ran this task. The login
                // instance reads the new result and runs the service itself in that case.
                // SAFETY: the task belongs to this account. Its action takes no parameters.
                if let Err(failure) = unsafe { task.task.Run(&VARIANT::default()) }
                    && failure.code() != SCHED_E_ALREADY_RUNNING
                    && (!password_failed(failure.code().0) || !startup.is_login_enabled)
                {
                    return Err(failure.into());
                }
            }
            if let Some(login) = tasks.login.filter(|entry| entry.action.starts_at_login()) {
                run_login_task(&login)?;
            }
            Ok(())
        })
    }

    fn uninstall(&self) -> io::Result<()> {
        let _writer = hold::change_registration()?;
        with_account(|account| {
            let tasks = account.tasks()?;
            // Keep a new service from publishing a replacement token during removal.
            let Some(_guard) = take_mutex()? else {
                return Err(io::Error::other("the background service is still running"));
            };
            let login = tasks.login.as_ref().map(|entry| &entry.action);
            let signed = tasks.signed_out.as_ref().map(|entry| &entry.action);
            if signed.is_some() {
                if !account.tasks()?.matches(login, signed) {
                    return Err(io::Error::other(REGISTRATION_CHANGED));
                }
                account.remove(SIGNED_OUT)?;
            }
            if login.is_some() {
                if !account.tasks()?.matches(login, None) {
                    return Err(io::Error::other(REGISTRATION_CHANGED));
                }
                account.remove(LOGIN)?;
            }
            let folder = daemon_run_folder()?;
            if let Some(parent) = folder.hold_private_if_present().map_err(io::Error::other)? {
                for file in [RunFile::Token, RunFile::Status, RunFile::BridgeProgram] {
                    folder.remove_file(&parent, &file.path(&folder))?;
                }
            }
            Ok(())
        })
    }
}

/// Checks the current login action before the banner helper serves the account. Fails if
/// its registration is missing, disabled, unreadable or belongs to another program.
pub(crate) fn needs_login_service() -> io::Result<bool> {
    with_account(|account| {
        let tasks = account.tasks()?;
        let startup = tasks.startup()?;
        startup.require_startable()?;
        let Some(login) = tasks.login else {
            return Err(foreign_task(LOGIN));
        };
        if !login.action.starts_at_login()
            || !login.action.banners
            || read_running_program_path()? != RunningProgramPath::OnDisk(login.action.program)
        {
            return Err(foreign_task(LOGIN));
        }
        Ok(tasks
            .signed_out
            .as_ref()
            .is_none_or(|task| !task.serves_login())
            || matches!(
                startup.while_signed_out,
                WhileSignedOut::Off | WhileSignedOut::PasswordOutOfDate
            ))
    })
}

/// Starts the interactive listener after a service restart while someone is still signed in.
pub(crate) fn service_started() -> io::Result<()> {
    if can_reach_display(&[]) {
        return Ok(());
    }
    with_account(|account| {
        let tasks = account.tasks()?;
        let startup = tasks.startup()?;
        startup.require_startable()?;
        if matches!(
            startup.while_signed_out,
            WhileSignedOut::On | WhileSignedOut::WslSessionsWait
        ) && let Some(login) = tasks.login.filter(|entry| entry.action.starts_at_login())
        {
            if read_running_program_path()?
                != RunningProgramPath::OnDisk(login.action.program.clone())
            {
                return Err(foreign_task(SIGNED_OUT));
            }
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

fn with_account<T>(operation: impl FnOnce(&mut Account) -> io::Result<T>) -> io::Result<T> {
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
    let result = Account::connect().and_then(|mut account| operation(&mut account));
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

    fn ensure_folder(&mut self) -> io::Result<ITaskFolder> {
        if let Some(folder) = &self.folder {
            return Ok(folder.clone());
        }
        // SAFETY: a live local scheduler. The new folder inherits the scheduler's permissions.
        let folder = unsafe {
            self.scheduler
                .GetFolder(&"\\".into())?
                .CreateFolder(&APP_DISPLAY_NAME.into(), &VARIANT::default())?
        };
        self.folder = Some(folder.clone());
        Ok(folder)
    }

    fn definition(&self, registration: &Action, signed_out: bool) -> io::Result<ITaskDefinition> {
        let path = registration
            .program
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
                .SetSource(&registration_source(registration.owner).into())?;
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
            if registration.triggers.starts_at_boot() {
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
            if registration.banners {
                action.SetArguments(&BANNERS_MODE.into())?;
            }
            Ok(task)
        }
    }

    fn register_signed_out(
        &self,
        selection: &SelectedService,
        registration: &Action,
    ) -> io::Result<()> {
        let definition = self.definition(registration, true)?;
        let mut xml = BSTR::new();
        // SAFETY: the local definition writes one owned string into the live output.
        unsafe { definition.XmlText(&raw mut xml) }?;
        let run = daemon_run_folder()?;
        create_private_run_folder(&run.folder_path)?;
        let name = staging_name()?;
        let _guard = hold_parents(&run.folder_path, Path::new(&name), false)?;
        let parent = run
            .hold_private_if_present()
            .map_err(io::Error::other)?
            .ok_or(io::ErrorKind::NotFound)?;
        let path = run.folder_path.join(name);
        // Task Scheduler serializes its definition as UTF-16. Only its own console reads a
        // password, directly from the terminal, with no intermediary pipe or shell.
        let bytes: Vec<_> = std::iter::once(0xfeff_u16)
            .chain(xml.iter().copied())
            .flat_map(u16::to_le_bytes)
            .collect();
        let selected = stage_task_file(&run, &parent, &path, &bytes)?;
        let facts = file_facts_of(&selected)?;
        let result = (|| {
            // schtasks need only share read access. The writer has closed, so prove both
            // identity and contents again with writes and deletion denied until it exits.
            let mut guard = File::options()
                .read(true)
                .share_mode(FILE_SHARE_READ)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .open(&path)?;
            run.verify_file(&parent, &path, &guard)?;
            FolderSecurity::check_private_file(&guard)?;
            if file_facts_of(&guard)? != facts || usize::try_from(facts.size) != Ok(bytes.len()) {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let mut actual = vec![0; bytes.len()];
            guard.read_exact(&mut actual)?;
            if actual != bytes {
                return Err(io::ErrorKind::InvalidData.into());
            }
            selection.checked_program()?;
            self.install_task_file(&path)
        })();
        let cleanup = run.remove_selected_file(&parent, &path, &selected, facts);
        match (result, cleanup) {
            (Err(error), Err(cleanup)) => Err(io::Error::other(format!(
                "{error}. Could not remove the task definition: {cleanup}"
            ))),
            (result, cleanup) => result.and(cleanup),
        }
    }

    fn install_task_file(&self, path: &Path) -> io::Result<()> {
        let status = Command::new(system_folder().join("schtasks.exe"))
            .args([
                "/create",
                "/tn",
                &format!(r"\{APP_DISPLAY_NAME}\{SIGNED_OUT}"),
                "/xml",
            ])
            .arg(path)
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
        let folder = self
            .folder
            .as_ref()
            .ok_or_else(|| io::Error::other(REGISTRATION_CHANGED))?;
        // SAFETY: the task was checked against this account and the application's source.
        unsafe { folder.DeleteTask(&name.into(), 0) }?;
        Ok(())
    }
}

fn register_login(
    folder: &ITaskFolder,
    task: &ITaskDefinition,
    user: &str,
    replaces: bool,
) -> io::Result<()> {
    let flags = if replaces { TASK_UPDATE } else { TASK_CREATE };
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
