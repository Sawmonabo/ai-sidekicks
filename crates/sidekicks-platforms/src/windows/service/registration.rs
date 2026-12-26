//! The two named Task Scheduler entries make up one account registration. Read both
//! actions before selecting a service, even if Windows has disabled one of them.

use std::ffi::OsString;
use std::io;
use std::os::windows::ffi::OsStringExt as _;
use std::path::{Path, PathBuf};

use ::windows::Win32::Foundation::VARIANT_FALSE;
use ::windows::Win32::System::TaskScheduler::{
    IExecAction, ILogonTrigger, IRegisteredTask, ITaskDefinition, ITaskFolder, TASK_ENUM_HIDDEN,
    TASK_LOGON_INTERACTIVE_TOKEN, TASK_LOGON_PASSWORD, TASK_RUNLEVEL_LUA, TASK_STATE,
    TASK_STATE_QUEUED, TASK_STATE_RUNNING, TASK_TRIGGER_BOOT, TASK_TRIGGER_LOGON,
};
use ::windows::Win32::System::Variant::VARIANT;
use ::windows::core::{BSTR, Interface as _};
use windows_sys::Win32::UI::Shell::IsUserAnAdmin;

use super::{
    Account, LOGIN, SIGNED_OUT, foreign_task, hold, optional, password_failed, registration_source,
};
use crate::service::{BANNERS_MODE, ScheduledProcess, ScheduledStartup, WhileSignedOut};
use crate::windows::process_user::account_sid_text;
use crate::windows::volume::is_local_drive_path;
use crate::{ServiceOwner, entry_identity, real_path};

pub(super) const REPAIR_PAIR: &str = "The background service tasks do not match. Run \
    sidekicks daemon install --while-signed-out again.";

#[derive(PartialEq)]
pub(super) struct Triggers {
    logon: bool,
    boot: Option<bool>,
}

#[derive(PartialEq)]
pub(super) struct Action {
    pub(super) owner: ServiceOwner,
    pub(super) program: PathBuf,
    pub(super) banners: bool,
    pub(super) enabled: bool,
    pub(super) triggers: Triggers,
}

pub(super) struct Registration {
    pub(super) task: IRegisteredTask,
    pub(super) action: Action,
    state: TASK_STATE,
}

pub(super) struct Tasks {
    pub(super) login: Option<Registration>,
    pub(super) signed_out: Option<Registration>,
}

impl Triggers {
    pub(super) fn for_install(signed_out: bool) -> Self {
        // SAFETY: the query uses the caller's token and takes no arguments.
        let boot = signed_out && unsafe { IsUserAnAdmin() } != 0;
        Self {
            logon: true,
            boot: boot.then_some(true),
        }
    }

    pub(super) fn starts_at_boot(&self) -> bool {
        self.boot == Some(true)
    }
}

impl Action {
    pub(super) fn starts_at_login(&self) -> bool {
        self.enabled && self.triggers.logon
    }

    pub(super) fn can_start(&self) -> bool {
        self.enabled && (self.triggers.logon || self.triggers.starts_at_boot())
    }
}

impl Registration {
    fn in_progress(&self) -> bool {
        matches!(self.state, TASK_STATE_RUNNING | TASK_STATE_QUEUED)
    }

    pub(super) fn serves_login(&self) -> bool {
        self.in_progress() || self.action.starts_at_login()
    }
}

impl Account {
    pub(super) fn tasks(&self) -> io::Result<Tasks> {
        let Some(folder) = &self.folder else {
            return Ok(Tasks {
                login: None,
                signed_out: None,
            });
        };
        reject_renamed_tasks(folder)?;
        let login = self.read_task(folder, LOGIN)?;
        let signed_out = self.read_task(folder, SIGNED_OUT)?;
        if let (Some(login), Some(signed)) = (&login, &signed_out)
            && login.action.owner != signed.action.owner
        {
            return Err(foreign_task(SIGNED_OUT));
        }
        Ok(Tasks { login, signed_out })
    }

    fn read_task(&self, folder: &ITaskFolder, name: &str) -> io::Result<Option<Registration>> {
        // SAFETY: local COM interfaces stay in their apartment. Every output slot is live.
        unsafe {
            let Some(task) = optional(folder.GetTask(&name.into()))? else {
                return Ok(None);
            };
            let definition = task.Definition()?;
            let principal = definition.Principal()?;
            let mut user = BSTR::new();
            let mut level = TASK_RUNLEVEL_LUA;
            let mut logon = TASK_LOGON_INTERACTIVE_TOKEN;
            principal.UserId(&raw mut user)?;
            principal.RunLevel(&raw mut level)?;
            principal.LogonType(&raw mut logon)?;
            let expected_logon = if name == LOGIN {
                TASK_LOGON_INTERACTIVE_TOKEN
            } else {
                TASK_LOGON_PASSWORD
            };
            let owner = owner(&definition)?;
            let actions = definition.Actions()?;
            let mut count = 0;
            actions.Count(&raw mut count)?;
            if task.Name()? != name
                || owner == ServiceOwner::None
                || level != TASK_RUNLEVEL_LUA
                || logon != expected_logon
                || count != 1
                || !self.is_user(&user)?
            {
                return Err(foreign_task(name));
            }
            let action: IExecAction = actions.get_Item(1)?.cast()?;
            let mut path = BSTR::new();
            let mut arguments = BSTR::new();
            let mut directory = BSTR::new();
            action.Path(&raw mut path)?;
            action.Arguments(&raw mut arguments)?;
            action.WorkingDirectory(&raw mut directory)?;
            let program = PathBuf::from(OsString::from_wide(&path));
            let banners = arguments == BANNERS_MODE;
            if !is_local_drive_path(&program)
                || program
                    .to_str()
                    .is_none_or(|path| path.contains(['%', '\0']))
                || !directory.is_empty()
                || (!arguments.is_empty() && (name != LOGIN || !banners))
            {
                return Err(foreign_task(name));
            }
            let enabled = task.Enabled()? != VARIANT_FALSE;
            Ok(Some(Registration {
                state: task.State()?,
                task,
                action: Action {
                    owner,
                    program,
                    banners,
                    enabled,
                    triggers: self.read_triggers(&definition, name)?,
                },
            }))
        }
    }

    fn is_user(&self, user: &BSTR) -> io::Result<bool> {
        // Task Scheduler can return an alias even when registered with the token SID.
        Ok(!user.is_empty()
            && (user == &self.sid || account_sid_text(&OsString::from_wide(user))? == self.sid))
    }

    fn read_triggers(&self, definition: &ITaskDefinition, name: &str) -> io::Result<Triggers> {
        // SAFETY: all interfaces belong to this thread and write to initialized output slots.
        unsafe {
            let triggers = definition.Triggers()?;
            let mut count = 0;
            triggers.Count(&raw mut count)?;
            if count != 1 && !(name == SIGNED_OUT && count == 2) {
                return Err(foreign_task(name));
            }
            let mut logon = None;
            let mut boot = None;
            for index in 1..=count {
                let trigger = triggers.get_Item(index)?;
                let mut kind = TASK_TRIGGER_LOGON;
                trigger.Type(&raw mut kind)?;
                let mut active = VARIANT_FALSE;
                trigger.Enabled(&raw mut active)?;
                if kind == TASK_TRIGGER_LOGON && logon.is_none() {
                    let login: ILogonTrigger = trigger.cast()?;
                    let mut user = BSTR::new();
                    login.UserId(&raw mut user)?;
                    if !self.is_user(&user)? {
                        return Err(foreign_task(name));
                    }
                    logon = Some(active != VARIANT_FALSE);
                } else if kind == TASK_TRIGGER_BOOT && name == SIGNED_OUT && boot.is_none() {
                    boot = Some(active != VARIANT_FALSE);
                } else {
                    return Err(foreign_task(name));
                }
            }
            Ok(Triggers {
                logon: logon.ok_or_else(|| foreign_task(name))?,
                boot,
            })
        }
    }
}

impl Tasks {
    pub(super) fn matches(&self, login: Option<&Action>, signed_out: Option<&Action>) -> bool {
        self.login.as_ref().map(|entry| &entry.action) == login
            && self.signed_out.as_ref().map(|entry| &entry.action) == signed_out
    }

    pub(super) fn startup(&self) -> io::Result<ScheduledStartup> {
        let login = self.login.as_ref();
        let signed = self.signed_out.as_ref();
        let registration = login.or(signed);
        let while_signed_out = self.while_signed_out()?;
        let active = match while_signed_out {
            WhileSignedOut::On | WhileSignedOut::WslSessionsWait => signed,
            WhileSignedOut::PasswordOutOfDate | WhileSignedOut::Off => login,
        };
        let process = if let Some(entry) = registration {
            if login.is_none_or(|task| task.action.banners != signed.is_some())
                || signed.is_some_and(|task| task.action.program != entry.action.program)
            {
                ScheduledProcess::Unavailable {
                    reason: REPAIR_PAIR,
                    active: false,
                }
            } else {
                scheduled_process(&entry.action.program, active)?
            }
        } else {
            ScheduledProcess::Inactive
        };
        Ok(ScheduledStartup {
            process,
            owner: registration.map_or(ServiceOwner::None, |entry| entry.action.owner),
            is_login_enabled: login.is_some_and(|task| task.action.starts_at_login()),
            program: registration.map(|entry| entry.action.program.clone()),
            while_signed_out,
        })
    }

    fn while_signed_out(&self) -> io::Result<WhileSignedOut> {
        let Some(entry) = self.signed_out.as_ref() else {
            return Ok(WhileSignedOut::Off);
        };
        if !entry.in_progress() {
            if !entry.action.can_start() {
                return Ok(WhileSignedOut::Off);
            }
            // SAFETY: this task belongs to the current account and the COM apartment is alive.
            if password_failed(unsafe { entry.task.LastTaskResult()? }) {
                return Ok(WhileSignedOut::PasswordOutOfDate);
            }
            // Boot is still registered, but this sign-in started only the interactive
            // helper. It has to serve the account until the next signed-out start.
            if !entry.serves_login() && self.login.as_ref().is_some_and(Registration::in_progress) {
                return Ok(WhileSignedOut::Off);
            }
        }
        if hold::wsl_sessions_wait()? {
            return Ok(WhileSignedOut::WslSessionsWait);
        }
        Ok(WhileSignedOut::On)
    }
}

fn scheduled_process(
    program: &Path,
    active: Option<&Registration>,
) -> io::Result<ScheduledProcess> {
    let unavailable = ScheduledProcess::Unavailable {
        reason: "The background service program has moved. Install the service again.",
        active: false,
    };
    let path = match real_path(program) {
        Ok(path) if path == program && is_local_drive_path(&path) => path,
        Ok(_) => return Ok(unavailable),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(unavailable),
        Err(error) => return Err(error),
    };
    let file = entry_identity(&path)?;
    if !file.metadata.is_file() {
        return Ok(unavailable);
    }
    // The task engine's PID need not be the daemon's. Verify the active action against the
    // responder through its pinned process once the authenticated handshake has completed.
    if let Some(entry) = active
        && entry.state == TASK_STATE_RUNNING
        && hold::is_running()?
    {
        return Ok(ScheduledProcess::LoginTask {
            image: file.identity,
            banners: entry.action.banners,
        });
    }
    Ok(ScheduledProcess::Inactive)
}

fn reject_renamed_tasks(folder: &ITaskFolder) -> io::Result<()> {
    // SAFETY: the local collection and its tasks remain in the calling COM apartment.
    unsafe {
        let tasks = folder.GetTasks(TASK_ENUM_HIDDEN.0)?;
        for index in 1..=tasks.Count()? {
            let task = tasks.get_Item(&VARIANT::from(index))?;
            let name = task.Name()?;
            if name != LOGIN
                && name != SIGNED_OUT
                && owner(&task.Definition()?)? != ServiceOwner::None
            {
                return Err(io::Error::other(
                    "A background service task was renamed. Restore its name in Task Scheduler.",
                ));
            }
        }
    }
    Ok(())
}

fn owner(definition: &ITaskDefinition) -> io::Result<ServiceOwner> {
    let mut source = BSTR::new();
    // SAFETY: the local definition writes an owned string to this live slot.
    unsafe { definition.RegistrationInfo()?.Source(&raw mut source) }?;
    Ok(if source == registration_source(ServiceOwner::App) {
        ServiceOwner::App
    } else if source == registration_source(ServiceOwner::CommandLine) {
        ServiceOwner::CommandLine
    } else {
        ServiceOwner::None
    })
}
