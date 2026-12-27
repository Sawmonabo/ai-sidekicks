//! Install project plugins only on the daemon's account homes. Each connected service remembers
//! the revisions it loaded, and a fresh connection restores its extra roots before any listing.

use std::collections::HashMap;
use std::sync::{Arc, Weak};

use serde_json::json;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_platforms::wsl::process_path;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::session_pack::SkillPack;
use tokio_util::sync::CancellationToken;

use super::CodexService;
use super::running_turns::CodexTurnLease;
use crate::DESCRIPTOR;
use crate::app_server_protocol::{PLUGIN_INSTALL_METHOD, SKILLS_EXTRA_ROOTS_SET_METHOD};
use crate::plugins::accounts;
use crate::privacy::LaunchSettings;
use crate::service::process::LaunchFolders;
use crate::session::errors::CodexError;
use crate::transport::connection::{CodexAppServerConnection, CodexRequests};

/// The pack revisions installed for this connection, serialized across the home's sessions.
#[derive(Default)]
pub(super) struct InstalledSkills {
    connection: Weak<CodexAppServerConnection>,
    revisions: HashMap<String, String>,
    // None means a redial or retained service still needs its roots replaced.
    has_personal_root: Option<bool>,
}

impl CodexService {
    /// Installs the session's current pack as a unit, before any thread start or skill listing.
    pub(crate) async fn load_skill_pack(
        &self,
        session_id: SessionId,
        account: &ProviderAccountId,
        expected: &CodexAppServerConnection,
    ) -> Result<Arc<SkillPack>, CodexError> {
        if !accounts::managed(self, &self.launch_personal_home()) {
            return Ok(Arc::default());
        }
        let source = self
            .dependencies
            .session_packs
            .require_port()
            .map_err(|error| CodexError::Driver(DriverError::Internal(Box::new(error))))?;
        // First activation can deliver a watched settings change to this very
        // service. Read and install the latest revision under one lock only
        // after activation has released the registry roots.
        let prepare = source
            .select_skills(session_id, DESCRIPTOR.provider_id())
            .await
            .map_err(CodexError::Driver)?;
        let mut installed = self.installed_skills.lock().await;
        let pack = prepare.await.map_err(CodexError::Driver)?;
        let connection = self.connection()?;
        if !std::ptr::eq(connection.as_ref(), expected) {
            return Err(crate::service::command::changed_command_home());
        }
        let (payer, login) = self.hold_settings_payer(account, &connection)?;
        let personal = self.launch_personal_home();
        let first = !installed.connection.ptr_eq(&Arc::downgrade(&connection));
        let install = first || installed.revisions.get(&pack.name) != Some(&pack.plugin_revision);
        // Every session follows the latest personal choices, including when it
        // shares a connection and a pack revision with another session.
        let (settings, plugins_enabled) = self
            .refresh_settings(&connection, &login, first, !pack.plugins.is_empty())
            .await?;
        let guards = [self.plugin_withdrawal(), &login];
        let requests = CodexRequests::for_plugins(&connection, self, &settings, &guards);
        if first {
            installed.revisions.clear();
            // A redial may reach the previous process, whose extra roots survived the
            // disconnect. A retained service may also remember an earlier registration.
            let retained = self.lock_live().retained;
            let empty = installed.connection.ptr_eq(&Weak::new())
                || installed.has_personal_root == Some(false);
            installed.has_personal_root = (empty && !retained).then_some(false);
            installed.connection = Arc::downgrade(&connection);
        }
        let skills = personal.join("skills");
        let exists = self.has_personal_skills(&personal).await?;
        if installed.has_personal_root != Some(exists) {
            let roots = if !exists {
                Vec::new()
            } else if self.dependencies.guest.is_some() {
                vec![process_path(&skills)]
            } else {
                vec![skills.to_string_lossy().into_owned()]
            };
            installed.has_personal_root = None;
            requests
                .request(SKILLS_EXTRA_ROOTS_SET_METHOD, &json!({"extraRoots": roots}))
                .await?;
            self.check_settings_admission(&connection, &login)?;
            installed.has_personal_root = Some(exists);
        }
        if !plugins_enabled {
            // Native folders remain selectable without their plugin neighbors.
            // A policy change must also replace the pack on a running thread.
            self.check_settings_admission(&connection, &login)?;
            return Ok(Arc::new(SkillPack {
                installed: Arc::clone(&pack.installed),
                disabled_paths: pack.disabled_paths.clone(),
                disabled_names: pack.disabled_names.clone(),
                grants: pack
                    .grants
                    .iter()
                    .filter(|grant| grant.plugin.is_none() && grant.installed_plugin_id.is_none())
                    .cloned()
                    .collect(),
                revision: format!("native:{}", pack.revision),
                ..SkillPack::default()
            }));
        }
        if install {
            for plugin in pack.plugins.keys() {
                requests
                    .request(
                        PLUGIN_INSTALL_METHOD,
                        &json!({
                            "marketplacePath":pack.marketplace, "pluginName":plugin
                        }),
                    )
                    .await?;
            }
        }
        self.check_settings_admission(&connection, &login)?;
        let newly_installed = install
            && installed
                .revisions
                .insert(pack.name.clone(), pack.plugin_revision.clone())
                .is_none();
        drop(payer);
        drop(installed);
        if newly_installed {
            source.plugins_installed();
        }
        Ok(pack)
    }

    /// Serialize a personal save or plugin refresh with project pack updates.
    pub(crate) async fn refresh_personal_settings(
        &self,
        reconcile: bool,
    ) -> Result<(), CodexError> {
        let _installed = self.installed_skills.lock().await;
        let connection = self.connection()?;
        let account = self
            .provider_account_id()
            .ok_or_else(|| CodexError::Transport {
                detail: "Codex has not confirmed the account for this service.".to_owned(),
                cause: None,
            })?;
        let (_payer, login) = self.hold_settings_payer(&account, &connection)?;
        self.refresh_settings(&connection, &login, reconcile, false)
            .await?;
        Ok(())
    }

    // The lease prevents a payer switch. Interactive login can replace that
    // payer's policy without switching or replacing the connection.
    fn hold_settings_payer(
        &self,
        account: &ProviderAccountId,
        connection: &CodexAppServerConnection,
    ) -> Result<(CodexTurnLease, CancellationToken), CodexError> {
        let payer = self.hold_payer(account, connection)?;
        Ok((payer, self.settings_admission()?))
    }

    fn check_settings_admission(
        &self,
        connection: &CodexAppServerConnection,
        login: &CancellationToken,
    ) -> Result<(), CodexError> {
        self.check_personal_connection(connection)?;
        if login.is_cancelled() || self.plugin_withdrawal().is_cancelled() {
            return Err(CodexError::Transport {
                detail: "The Codex account changed during the settings update.".to_owned(),
                cause: None,
            });
        }
        Ok(())
    }

    async fn refresh_settings(
        &self,
        connection: &CodexAppServerConnection,
        login: &CancellationToken,
        reconcile: bool,
        has_pack: bool,
    ) -> Result<(LaunchSettings, bool), CodexError> {
        self.check_settings_admission(connection, login)?;
        let settings = LaunchSettings::for_launch(self, &self.launch_personal_home()).await?;
        let guards = [self.plugin_withdrawal(), login];
        let requests = CodexRequests::for_plugins(connection, self, &settings, &guards);
        let required = self.effective_restrictions(&settings)?;
        let launch = self.current_launch();
        required.confirm(requests).await.inspect_err(|_| {
            if let Some(launch) = launch
                && self.check_personal_connection(connection).is_ok()
            {
                self.refuse_settings(launch, Some(login));
            }
        })?;
        self.check_settings_admission(connection, login)?;
        let plugins_enabled =
            accounts::refresh(self, connection, login, &settings, reconcile, has_pack).await?;
        self.check_settings_admission(connection, login)?;
        Ok((settings, plugins_enabled))
    }

    /// Stop new plugin writes at the service's existing withdrawal boundary.
    pub(crate) fn plugin_withdrawal(&self) -> &CancellationToken {
        &self.dependencies.switching.withdrawing
    }

    /// A guest's settings check already authenticated its local entry on the
    /// original distribution. Check the Windows account too, never a UNC path.
    pub(crate) async fn verify_plugin_home(&self) -> Result<(), CodexError> {
        let check = self.launch_check().ok_or_else(|| CodexError::Transport {
            detail: "The selected Codex folder is no longer available.".to_owned(),
            cause: None,
        })?;
        if self.dependencies.guest.is_none() {
            accounts::has_native_config(self).await?;
        } else if !matches!(check.folders, LaunchFolders::Switching(_)) {
            check
                .folders
                .verify()
                .await
                .map_err(|error| CodexError::Driver(crate::lifecycle::internal(error)))?;
        }
        if check.is_withdrawn() {
            return Err(CodexError::Transport {
                detail: "The Codex service no longer accepts plugin changes.".to_owned(),
                cause: None,
            });
        }
        Ok(())
    }

    /// A reconnect or restart during a file read must not redirect a settings write.
    pub(crate) fn check_personal_connection(
        &self,
        connection: &CodexAppServerConnection,
    ) -> Result<(), CodexError> {
        if connection.is_closed() || !std::ptr::eq(self.connection()?.as_ref(), connection) {
            return Err(CodexError::Transport {
                detail: "Codex connection changed".to_owned(),
                cause: None,
            });
        }
        self.check_personal_home()
    }
}
