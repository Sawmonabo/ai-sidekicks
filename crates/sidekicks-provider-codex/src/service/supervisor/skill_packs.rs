//! Install project plugins only on the daemon's account homes. Each connected service remembers
//! the revisions it loaded, and a fresh connection restores its extra roots before any listing.

use std::collections::HashMap;
use std::sync::{Arc, Weak};

use serde_json::json;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_platforms::wsl::process_path;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::session_pack::SkillPack;
use tokio_util::sync::CancellationToken;

use super::CodexService;
use crate::DESCRIPTOR;
use crate::app_server_protocol::{PLUGIN_INSTALL_METHOD, SKILLS_EXTRA_ROOTS_SET_METHOD};
use crate::privacy::LaunchSettings;
use crate::service::home::CodexHomeKind;
use crate::service::process::LaunchFolders;
use crate::session::errors::CodexError;
use crate::transport::connection::{CodexAppServerConnection, CodexRequests};

/// The pack revisions installed for this connection, serialized across the home's sessions.
#[derive(Default)]
pub(super) struct InstalledSkills {
    connection: Weak<CodexAppServerConnection>,
    revisions: HashMap<String, String>,
    disabled: bool,
    // None means a redial or retained service still needs its roots replaced.
    has_personal_root: Option<bool>,
}

impl CodexService {
    /// Only a managed account can host project plugins and home-specific extra roots.
    pub(super) fn uses_skill_packs(&self) -> bool {
        matches!(
            self.home.kind,
            CodexHomeKind::Account(_) | CodexHomeKind::ApiKeyAccount(_) | CodexHomeKind::Switching
        )
    }

    /// Installs the session's current pack as a unit, before any thread start or skill listing.
    pub(crate) async fn load_skill_pack(
        &self,
        session_id: SessionId,
    ) -> Result<Arc<SkillPack>, CodexError> {
        if !self.uses_skill_packs() {
            return Ok(Arc::default());
        }
        let mut installed = self.installed_skills.lock().await;
        let source = self
            .dependencies
            .session_packs
            .require_port()
            .map_err(|error| CodexError::Driver(DriverError::Internal(Box::new(error))))?;
        let pack = source
            .skills(session_id, DESCRIPTOR.provider_id())
            .await
            .map_err(CodexError::Driver)?;
        let connection = self.connection()?;
        let personal = self.launch_personal_home();
        self.check_personal_connection(&connection)?;
        let first = !installed.connection.ptr_eq(&Arc::downgrade(&connection));
        let changed = installed.revisions.get(&pack.name) != Some(&pack.plugin_revision);
        let settings = if first || changed && !installed.disabled {
            let settings = self.read_plugin_settings(&connection).await?;
            installed.disabled = self.effective_restrictions(&settings)?.no_plugins;
            if first && !installed.disabled {
                crate::plugins::accounts::refresh(self, &connection, &settings).await?;
            }
            Some(settings)
        } else {
            None
        };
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
            self.check_personal_connection(&connection)?;
            installed.has_personal_root = None;
            connection
                .request(SKILLS_EXTRA_ROOTS_SET_METHOD, &json!({"extraRoots": roots}))
                .await?;
            installed.has_personal_root = Some(exists);
        }
        if installed.disabled {
            // Do not claim a skipped plugin pack, or enable its MCP servers. Keep
            // independent exclusions for the person's native skills.
            self.check_personal_connection(&connection)?;
            return Ok(Arc::new(SkillPack {
                installed: Arc::clone(&pack.installed),
                disabled_paths: pack.disabled_paths.clone(),
                disabled_names: pack.disabled_names.clone(),
                revision: pack.revision.clone(),
                ..SkillPack::default()
            }));
        }
        if changed || first {
            let settings = settings
                .as_ref()
                .expect("new pack revisions verify launch settings");
            let guards = [self.plugin_withdrawal()];
            let requests = CodexRequests::for_plugins(&connection, self, settings, &guards);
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
            if installed
                .revisions
                .insert(pack.name.clone(), pack.plugin_revision.clone())
                .is_none()
            {
                source.plugins_installed();
            }
        }
        self.check_personal_connection(&connection)?;
        Ok(pack)
    }

    /// Refreshes the terminal's plugins between project pack updates.
    pub(crate) async fn refresh_plugins(&self) -> Result<(), CodexError> {
        let mut installed = self.installed_skills.lock().await;
        let connection = self.connection()?;
        let settings = self.read_plugin_settings(&connection).await?;
        installed.disabled = self.effective_restrictions(&settings)?.no_plugins;
        if !installed.disabled {
            crate::plugins::accounts::refresh(self, &connection, &settings).await?;
        }
        self.check_personal_connection(&connection)
    }

    async fn read_plugin_settings(
        &self,
        connection: &CodexAppServerConnection,
    ) -> Result<LaunchSettings, CodexError> {
        self.check_personal_connection(connection)?;
        let settings = LaunchSettings::for_launch(self, &self.launch_personal_home()).await?;
        let required = self.effective_restrictions(&settings)?;
        let launch = self.current_launch();
        required.confirm(connection).await.inspect_err(|_| {
            if let Some(launch) = launch
                && self.check_personal_connection(connection).is_ok()
            {
                self.refuse_settings(launch);
            }
        })?;
        self.check_personal_connection(connection)?;
        Ok(settings)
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
            crate::plugins::accounts::has_native_config(self).await?;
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
