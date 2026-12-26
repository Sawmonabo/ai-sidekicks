//! The login that authorized a rule read or edit. A guest receives only
//! the selected folder and its identity. Credentials stay on the host.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};

use sidekicks_platforms::wsl::{guest_environment, guest_folders, process_path};
use sidekicks_platforms::{DirectoryIdentity, PathRules, Spawner};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::installation::UpdateSource;
use sidekicks_provider::wsl::user_home;
use sidekicks_std::missing_entry::MissingEntry;
use tokio_util::sync::CancellationToken;

use super::CodexRulesError;
use super::loading::CodexRuleFolder;
use crate::service::command::{catalog::CatalogLogin, changed_command_home};
use crate::service::home::{CodexHomeKind, CodexServiceKind, PersonalHome, personal_home};
use crate::service::registry::personal_folder::read::{
    PersonalFolder, check_guest_personal_folder,
};
use crate::service::supervisor::CodexService;
use crate::service::supervisor::running_turns::CodexTurnLease;
use crate::session::errors::CodexError;
use crate::transport::connection::CodexAppServerConnection;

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

#[derive(Clone, serde::Serialize, serde::Deserialize)]
enum Root {
    // A conversation reads directly on its existing launch.
    Launch,
    Missing,
    Present(PathBuf, DirectoryIdentity),
}

/// Keep the original folder through every wait, even for a project-only edit.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct RuleLogin {
    pub(super) selected: PathBuf,
    #[serde(skip)]
    current: Option<Current>,
    root: Root,
    #[serde(skip)]
    credential: Option<Arc<CatalogLogin>>,
    #[serde(skip)]
    admission: Option<(Weak<CodexService>, CancellationToken)>,
}

impl RuleLogin {
    /// Native reads follow the same login resolver as the launch.
    pub(crate) fn selected(service: &CodexService) -> Self {
        Self {
            selected: PathBuf::from(process_path(&service.launch_personal_home())),
            root: Root::Launch,
            credential: None,
            admission: None,
            current: Some(Current::Native(
                service.dependencies().personal_home.clone(),
            )),
        }
    }

    // A session can be on a switching service. Hold its actual payer before
    // the first request. Personal services need no account, signed in or not.
    pub(super) fn begin_read(
        service: &Arc<CodexService>,
        connection: &CodexAppServerConnection,
    ) -> Result<(Self, Option<CodexTurnLease>), CodexError> {
        let mut login = Self::selected(service);
        if service.home().kind == CodexHomeKind::PersonalFolder {
            return Ok((login, None));
        }
        let payer = service
            .provider_account_id()
            .ok_or_else(changed_command_home)?;
        let lease = service.hold_payer(&payer, connection)?;
        login.admission = Some((Arc::downgrade(service), service.settings_admission()?));
        login.credential = Some(Arc::new(CatalogLogin::capture(service, connection)?));
        Ok((login, Some(lease)))
    }

    pub(super) fn confirm_read(
        &self,
        service: &CodexService,
        connection: &CodexAppServerConnection,
    ) -> Result<(), CodexError> {
        service.check_personal_connection(connection)?;
        self.check_account()
    }

    pub(super) fn check_account(&self) -> Result<(), CodexError> {
        let Some(credential) = &self.credential else {
            return Ok(());
        };
        let Some((live, token)) = &self.admission else {
            return credential.verify_credential();
        };
        let service = live.upgrade().ok_or_else(changed_command_home)?;
        if token.is_cancelled() {
            return Err(changed_command_home());
        }
        credential.verify(&service)
    }

    // Credentials never cross the WSL channel. Retain the active payers and
    // withdraw the request on the host even while it waits for a stream.
    pub(super) async fn guest_edit<'a, T>(
        logins: impl IntoIterator<Item = &'a Self>,
        send: impl Future<Output = Result<T, DriverError>>,
    ) -> Result<T, DriverError> {
        let mut leases = Vec::new();
        let mut guards = Vec::new();
        for login in logins {
            let Some(credential) = &login.credential else {
                continue;
            };
            if let Some((live, token)) = &login.admission {
                let service = live.upgrade().ok_or_else(changed_command_home)?;
                leases.push(service.lease_turn());
                guards.push(token);
                guards.extend(credential.guards(true));
            } else {
                guards.extend(credential.credential_guards());
            }
            login.check_account()?;
        }
        if guards.is_empty() {
            return send.await;
        }
        let withdrawn = guards.iter().map(|token| Box::pin(token.cancelled()));
        tokio::select! {
            biased;
            _ = futures::future::select_all(withdrawn) => Err(changed_command_home().into()),
            result = send => result,
        }
    }

    pub(super) fn for_listing(&mut self, service: &CodexService, selected: &PersonalFolder) {
        self.root = selected
            .original()
            .map_or(Root::Missing, |(path, identity)| {
                Root::Present(path.to_owned(), identity)
            });
        // A temporary reader stops at the end of this home read. Its registration
        // and credential remain authoritative even when the socket does not.
        if service.kind() == CodexServiceKind::Transient {
            self.admission = None;
        }
    }

    pub(super) fn missing(&self) -> bool {
        matches!(self.root, Root::Missing)
    }

    // Run on the disk owner, including immediately before an edit.
    pub(super) fn verify_root(&self) -> io::Result<()> {
        let matches = match &self.root {
            Root::Launch => true,
            Root::Missing => {
                let root = UpdateSource::profile_location(&self.selected)?;
                root.symlink_metadata().none_if_missing()?.is_none()
            }
            Root::Present(expected, identity) => {
                let root = UpdateSource::profile_location(&self.selected)?;
                root == *expected && DirectoryIdentity::read(&root)? == *identity
            }
        };
        if !matches {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(())
    }

    pub(super) fn verify_original(&self, folder: &Path) -> io::Result<()> {
        match &self.root {
            Root::Launch if UpdateSource::profile_location(&self.selected)? == folder => Ok(()),
            Root::Present(root, _) if root == folder => self.verify_root(),
            _ => Err(io::ErrorKind::PermissionDenied.into()),
        }
    }

    pub(super) fn guest(selected: PathBuf, spawner: &Spawner) -> io::Result<Self> {
        let login = Self {
            selected,
            current: Some(Current::Guest(spawner.clone())),
            root: Root::Launch,
            credential: None,
            admission: None,
        };
        login.verify()?;
        Ok(login)
    }

    pub(super) fn verify(&self) -> io::Result<()> {
        self.check_account().map_err(io::Error::other)?;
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
        login.current = Some(Current::Guest(spawner.clone()));
        login.verify()?;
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
