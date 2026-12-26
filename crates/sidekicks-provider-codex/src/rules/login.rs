//! The login that authorized a rule read or edit. A guest receives only
//! the selected path and binds it to its own running login before any use.

use std::io;
use std::path::PathBuf;

use sidekicks_platforms::wsl::{guest_environment, guest_folders, process_path};
use sidekicks_platforms::{PathRules, Spawner};
use sidekicks_provider::wsl::user_home;

use super::CodexRulesError;
use super::loading::CodexRuleFolder;
use crate::service::home::{PersonalHome, personal_home};
use crate::service::registry::personal_folder::read::check_guest_personal_folder;
use crate::service::supervisor::CodexService;

/// Resolve the personal folder from the distribution's own login environment.
pub(super) struct GuestFolders {
    pub(super) home: PathBuf,
    pub(super) personal: PathBuf,
    pub(super) is_default: bool,
}

pub(super) fn guest_personal_home(spawner: &Spawner) -> io::Result<GuestFolders> {
    let login = guest_environment(spawner)?.snapshot();
    let home = user_home(&login)?.to_owned();
    let (personal, is_default) = personal_home(&login, &home, PathRules::Posix);
    Ok(GuestFolders {
        home,
        personal,
        is_default,
    })
}

#[derive(Clone)]
enum Current {
    Native(PersonalHome),
    Guest(Spawner),
}

/// Keep the original folder through every wait, even for a project-only edit.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct RuleLogin {
    pub(super) selected: PathBuf,
    #[serde(skip)]
    current: Option<Current>,
}

impl RuleLogin {
    /// Native reads follow the same login resolver as the launch.
    pub(crate) fn selected(service: &CodexService) -> Self {
        Self {
            selected: PathBuf::from(process_path(&service.launch_personal_home())),
            current: Some(Current::Native(
                service.dependencies().personal_home.clone(),
            )),
        }
    }

    pub(super) fn guest(selected: PathBuf, spawner: &Spawner) -> io::Result<Self> {
        let login = Self {
            selected,
            current: Some(Current::Guest(spawner.clone())),
        };
        login.verify()?;
        Ok(login)
    }

    pub(super) fn verify(&self) -> io::Result<()> {
        match &self.current {
            Some(Current::Native(home)) if home.current() == self.selected => Ok(()),
            Some(Current::Guest(spawner)) => {
                guest_folders(spawner)?.verify()?;
                check_guest_personal_folder(&self.selected, &guest_personal_home(spawner)?.personal)
            }
            _ => Err(io::ErrorKind::PermissionDenied.into()),
        }
    }

    pub(super) fn check(&self) -> Result<(), CodexRulesError> {
        self.verify().map_err(|failure| CodexRulesError::Read {
            path: self.selected.clone(),
            failure,
        })
    }
}

impl CodexRuleFolder {
    pub(super) fn bind_login(&mut self, spawner: &Spawner) -> io::Result<()> {
        let login = self.login.as_mut().ok_or(io::ErrorKind::InvalidData)?;
        *login = RuleLogin::guest(login.selected.clone(), spawner)?;
        if let Some(source) = &self.personal {
            check_guest_personal_folder(&source.home, &login.selected)?;
        }
        Ok(())
    }

    pub(super) fn check_login(&self) -> Result<(), CodexRulesError> {
        if let Some(login) = &self.login {
            login.check()?;
        }
        Ok(())
    }
}
